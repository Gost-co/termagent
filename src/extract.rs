//! Content extraction written from scratch: readability-style main-content
//! scoring, reduction of a DOM tree to compact semantic markdown, link/control
//! reference tables, chunking, page diffing and in-page search.
//!
//! Token-saving ideas implemented here:
//!  * scripts/styles/nav/footer/forms/hidden subtrees never reach the output
//!  * only the highest-density content subtree is rendered (unless --full)
//!  * link URLs are replaced by short refs ([L12]) collected in a side table
//!  * emphasis markup is dropped; headings/lists/tables/code are preserved
//!  * boilerplate lines repeated 3+ times are emitted at most twice
//!  * output can be paged in ~1k-token chunks instead of one giant blob

use crate::html::Document;
use crate::util::{collapse_ws, contains_ci_ascii, est_tokens, resolve_url, starts_with_ci_ascii};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Debug, Clone)]
pub struct LinkRef {
    pub id: String,
    pub text: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct Control {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub label: String,
    pub value: String,
    pub checked: bool,
    pub options: Vec<String>,
    pub action: Option<String>,
    pub method: String,
    pub form_index: Option<usize>,
    pub enctype: String,
}

#[derive(Debug, Clone)]
pub struct OutlineItem {
    pub level: u8,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Page {
    pub title: String,
    pub description: String,
    pub markdown: String,
    pub plain: String,
    pub outline: Vec<OutlineItem>,
    pub links: Vec<LinkRef>,
    pub controls: Vec<Control>,
    pub main_tag: String,
    pub dropped_dup_lines: usize,
    pub tables: usize,
    pub structured: String,
    pub tables_data: Vec<Vec<Vec<String>>>,
}

#[derive(Debug, Clone)]
pub struct ExtractOpts {
    pub full: bool,
    pub inline_links: bool,
    pub include_images: bool,
}

impl Default for ExtractOpts {
    fn default() -> Self {
        ExtractOpts {
            full: false,
            inline_links: false,
            include_images: true,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Stats {
    text_len: usize,
    link_len: usize,
    p_count: usize,
    heading_count: usize,
}

/// One bottom-up pass (parent indices are always < child indices in our arena).
fn compute_stats(doc: &Document) -> Vec<Stats> {
    let mut st = vec![Stats::default(); doc.nodes.len()];
    for i in (0..doc.nodes.len()).rev() {
        let node = &doc.nodes[i];
        if &*node.tag == "#text" {
            st[i].text_len = node.text.trim().len(); // bytes: only relative density matters
            continue;
        }
        let mut s = Stats::default();
        match &*node.tag {
            "p" => s.p_count = 1,
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => s.heading_count = 1,
            _ => {}
        }
        for &c in &node.children {
            s.text_len += st[c].text_len;
            s.link_len += st[c].link_len;
            s.p_count += st[c].p_count;
            s.heading_count += st[c].heading_count;
        }
        if &*node.tag == "a" {
            s.link_len = s.text_len;
        }
        st[i] = s;
    }
    st
}

fn is_skip_tag(tag: &str) -> bool {
    // Hard skips: never rendered, even with --full.
    matches!(
        tag,
        "script"
            | "style"
            | "noscript"
            | "svg"
            | "head"
            | "template"
            | "iframe"
            | "object"
            | "embed"
            | "form"
            | "select"
            | "textarea"
            | "button"
            | "input"
            | "link"
            | "meta"
            | "title"
            | "base"
            | "source"
    )
}

fn is_soft_skip_tag(tag: &str) -> bool {
    // Page chrome: skipped in main-content mode, rendered with --full.
    matches!(tag, "nav" | "footer" | "aside")
}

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
fn declarations_hide(decls: &str) -> bool {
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
fn parse_style_rules(css: &str) -> Vec<(String, String)> {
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
fn collect_style_rules(doc: &Document) -> Vec<String> {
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
fn style_rule_hidden(doc: &Document, id: usize, selectors: &[String], parents: &[usize]) -> bool {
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

fn has_skip_role(doc: &Document, id: usize, full: bool) -> bool {
    // A site header (<header> as a child of body) is usually chrome, but a
    // header inside <article> is content; only trust explicit roles plus
    // hidden-ish markup here, and let the density score handle wrappers.
    // Single pass over attrs, no allocations.
    for (k, v) in &doc.nodes[id].attrs {
        match k.as_str() {
            "hidden" => return true,
            "aria-hidden" if v.trim().eq_ignore_ascii_case("true") => return true,
            "role" => {
                // role is a token list; browsers honour the first token.
                let first = v.split_whitespace().next().unwrap_or("");
                if !full
                    && matches!(
                        first,
                        "navigation" | "banner" | "contentinfo" | "complementary" | "search"
                    )
                {
                    return true;
                }
            }
            "style" if declarations_hide(v) => return true,
            _ => {}
        }
    }
    false
}

fn boilerplate_hint(doc: &Document, id: usize) -> bool {
    for attr in ["class", "id"] {
        if let Some(v) = doc.attr(id, attr) {
            for hint in [
                "cookie",
                "popup",
                "modal",
                "newsletter",
                "signup",
                "share",
                "social",
                "toolbar",
                "widget",
                "related",
            ] {
                if contains_ci_ascii(v, hint) {
                    return true;
                }
            }
        }
    }
    false
}

struct Renderer<'a> {
    doc: &'a Document,
    base: String,
    opts: &'a ExtractOpts,
    stats: &'a [Stats],
    links: Vec<LinkRef>,
    link_ids: HashMap<String, String>,
    outline: Vec<OutlineItem>,
    tables: usize,
    tables_data: Vec<Vec<Vec<String>>>,
    style_rules: Vec<String>,
    parents: Vec<usize>,
}

impl Renderer<'_> {
    fn skip(&self, id: usize) -> bool {
        let node = &self.doc.nodes[id];
        if &*node.tag == "#text" {
            return false;
        }
        if is_skip_tag(&node.tag) {
            return true;
        }
        // Stage 1.4: a matching <style> rule that hides content drops the
        // subtree, in both main-content and --full modes.
        if style_rule_hidden(self.doc, id, &self.style_rules, &self.parents) {
            return true;
        }
        if self.opts.full {
            // --full renders chrome (nav/footer/aside, landmark roles) too;
            // only genuinely invisible subtrees are still dropped.
            return has_skip_role(self.doc, id, true);
        }
        if is_soft_skip_tag(&node.tag) || has_skip_role(self.doc, id, false) {
            return true;
        }
        // small boilerplate-looking widgets are dropped; big ones are left to scoring
        if self.stats[id].text_len < 2000 && boilerplate_hint(self.doc, id) {
            return true;
        }
        false
    }

    fn is_image_file_url(url: &str) -> bool {
        let path = url
            .split(['?', '#'])
            .next()
            .unwrap_or(url)
            .to_ascii_lowercase();
        [
            ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".bmp",
        ]
        .iter()
        .any(|e| path.ends_with(e))
    }

    fn subtree_has_img(doc: &Document, root: usize) -> bool {
        let mut stack = vec![root];
        let mut guard = 0usize;
        while let Some(id) = stack.pop() {
            if &*doc.nodes[id].tag == "img" {
                return true;
            }
            for &c in &doc.nodes[id].children {
                stack.push(c);
            }
            guard += 1;
            if guard > 5000 {
                break;
            }
        }
        false
    }

    fn link_ref(&mut self, url: &str, text: &str) -> String {
        if let Some(id) = self.link_ids.get(url) {
            return id.clone();
        }
        let id = format!("L{}", self.links.len() + 1);
        let shown: String = {
            let t = collapse_ws(text);
            if t.is_empty() {
                truncate_chars(url, 80)
            } else {
                truncate_chars(&t, 120)
            }
        };
        self.links.push(LinkRef {
            id: id.clone(),
            text: shown,
            url: url.to_string(),
        });
        self.link_ids.insert(url.to_string(), id.clone());
        id
    }

    fn push_text(cur: &mut String, text: &str) {
        // collapse whitespace, keep single separating spaces
        let mut last_ws = cur.ends_with(' ') || cur.is_empty();
        for c in text.chars() {
            if c.is_whitespace() {
                if !last_ws {
                    cur.push(' ');
                    last_ws = true;
                }
            } else {
                cur.push(c);
                last_ws = false;
            }
        }
    }

    fn flush(cur: &mut String, out: &mut Vec<String>) {
        let t = cur.trim();
        if !t.is_empty() {
            out.push(t.to_string());
        }
        cur.clear();
    }

    fn render_inline(&mut self, id: usize, cur: &mut String, depth: usize) {
        if depth > 200 {
            return;
        }
        let node = &self.doc.nodes[id];
        if &*node.tag == "#text" {
            Self::push_text(cur, &node.text);
            return;
        }
        if self.skip(id) {
            return;
        }
        let tag = &*node.tag;
        match tag {
            "br" => cur.push(' '),
            "a" => {
                let href = self.doc.attr(id, "href").unwrap_or("").trim();
                let mut text = String::new();
                for &c in &node.children {
                    self.render_inline(c, &mut text, depth + 1);
                }
                let text = squeeze(&text);
                if href.is_empty()
                    || href.starts_with('#')
                    || starts_with_ci_ascii(href, "javascript:")
                {
                    cur.push_str(&text);
                    return;
                }
                if starts_with_ci_ascii(href, "mailto:") || starts_with_ci_ascii(href, "tel:") {
                    if text.is_empty() {
                        cur.push_str(href);
                    } else if text.contains('@') || text == href.trim_start_matches("mailto:") {
                        cur.push_str(&text);
                    } else {
                        cur.push_str(&format!("{} ({})", text, href));
                    }
                    return;
                }
                let url = resolve_url(&self.base, href);
                if Self::is_image_file_url(&url)
                    && Self::subtree_has_img(self.doc, id)
                    && (text.is_empty() || text.chars().count() > 80)
                {
                    // Logo/file image anchor with long alt text: keep the
                    // words as prose, keep the file out of the link table.
                    if !text.is_empty() {
                        cur.push_str(&text);
                    }
                    return;
                }
                if text.is_empty() {
                    if self.opts.inline_links {
                        cur.push_str(&format!("<{}>", url));
                    } else {
                        let r = self.link_ref(&url, "");
                        cur.push_str(&format!("{} [{}]", truncate_chars(&url, 80), r));
                    }
                    return;
                }
                if text == url {
                    cur.push_str(&url);
                    return;
                }
                cur.push_str(&text);
                if self.opts.inline_links {
                    cur.push_str(&format!(" <{}>", url));
                } else {
                    let r = self.link_ref(&url, &text);
                    cur.push_str(&format!(" [{}]", r));
                }
            }
            "img" => {
                let alt = self.doc.attr(id, "alt").unwrap_or("");
                if self.opts.include_images && !alt.trim().is_empty() {
                    cur.push_str(&format!(" [img: {}]", collapse_ws(alt)));
                }
            }
            "code" => {
                let mut t = String::new();
                for &c in &node.children {
                    self.render_inline(c, &mut t, depth + 1);
                }
                let t = squeeze(&t);
                if !t.is_empty() {
                    cur.push_str(&format!("`{}`", t.replace('`', "'")));
                }
            }
            "input" | "select" | "textarea" | "button" => {}
            _ => {
                for &c in &node.children {
                    self.render_inline(c, cur, depth + 1);
                }
            }
        }
    }

    fn inline_children(&mut self, id: usize) -> String {
        let mut cur = String::new();
        for &c in &self.doc.nodes[id].children {
            self.render_inline(c, &mut cur, 0);
        }
        squeeze(&cur)
    }

    fn render(&mut self, id: usize, out: &mut Vec<String>, cur: &mut String, depth: usize) {
        if depth > 200 {
            // Pathologically deep nesting: flatten the remaining text
            // iteratively instead of dropping it (recursion guard).
            let mut stack: Vec<usize> = vec![id];
            let mut guard = 0usize;
            while let Some(nid) = stack.pop() {
                let node = &self.doc.nodes[nid];
                if &*node.tag == "#text" {
                    Self::push_text(cur, &node.text);
                } else if !self.skip(nid) {
                    for &c in node.children.iter().rev() {
                        stack.push(c);
                    }
                }
                guard += 1;
                if guard > 200_000 {
                    break;
                }
            }
            return;
        }
        let node = &self.doc.nodes[id];
        if &*node.tag == "#text" {
            Self::push_text(cur, &node.text);
            return;
        }
        if self.skip(id) {
            return;
        }
        let tag = node.tag.clone();
        match &*tag {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                Self::flush(cur, out);
                let lvl: u8 = (&*tag)[1..].parse().unwrap_or(1);
                let t = self.inline_children(id);
                if !t.is_empty() {
                    self.outline.push(OutlineItem {
                        level: lvl,
                        text: t.clone(),
                    });
                    out.push(format!("{} {}", "#".repeat(lvl as usize), t));
                }
            }
            "p" => {
                Self::flush(cur, out);
                let t = self.inline_children(id);
                if !t.is_empty() {
                    out.push(t);
                }
            }
            "pre" => {
                Self::flush(cur, out);
                let raw = self.doc.subtree_text(id, 64);
                let raw = raw.trim_matches('\n');
                out.push("```".to_string());
                if !raw.is_empty() {
                    out.push(raw.to_string());
                }
                out.push("```".to_string());
            }
            "blockquote" => {
                Self::flush(cur, out);
                let mut inner: Vec<String> = Vec::new();
                let mut icur = String::new();
                for &c in &self.doc.nodes[id].children {
                    self.render(c, &mut inner, &mut icur, depth + 1);
                }
                Self::flush(&mut icur, &mut inner);
                for line in inner {
                    out.push(format!("> {}", line));
                }
            }
            "ul" | "ol" => {
                Self::flush(cur, out);
                self.render_list(id, out, depth, 0);
            }
            "li" => {
                Self::flush(cur, out);
                self.render_list_item(id, out, depth, "- ".to_string(), 0);
            }
            "table" => {
                Self::flush(cur, out);
                self.render_table(id, out);
            }
            "dl" => {
                Self::flush(cur, out);
                for &c in &self.doc.nodes[id].children {
                    self.render(c, out, cur, depth + 1);
                }
                Self::flush(cur, out);
            }
            "dt" => {
                Self::flush(cur, out);
                let t = self.inline_children(id);
                if !t.is_empty() {
                    out.push(format!("**{}**", t));
                }
            }
            "dd" => {
                Self::flush(cur, out);
                let t = self.inline_children(id);
                if !t.is_empty() {
                    out.push(format!("  {}", t));
                }
            }
            "hr" => {
                Self::flush(cur, out);
                out.push("---".to_string());
            }
            "br" => {
                Self::flush(cur, out);
            }
            "figure" => {
                Self::flush(cur, out);
                for &c in &self.doc.nodes[id].children {
                    self.render(c, out, cur, depth + 1);
                }
                Self::flush(cur, out);
            }
            "figcaption" => {
                Self::flush(cur, out);
                let t = self.inline_children(id);
                if !t.is_empty() {
                    out.push(format!("_{}_", t));
                }
            }
            "div" | "section" | "article" | "main" | "body" | "html" | "header" | "span"
            | "fieldset" | "details" | "summary" | "#root" => {
                for &c in &self.doc.nodes[id].children {
                    self.render(c, out, cur, depth + 1);
                }
                if matches!(&*tag, "div" | "section" | "article" | "main" | "fieldset") {
                    Self::flush(cur, out);
                }
            }
            _ => {
                // inline-level or unknown element inside a block context
                self.render_inline(id, cur, depth);
            }
        }
    }

    fn render_list(&mut self, id: usize, out: &mut Vec<String>, depth: usize, indent: usize) {
        // Recursion guard: deeply nested lists (ul>ul>ul...) would otherwise
        // recurse unboundedly (render_list <-> render_list_item mutual
        // recursion has no iterative flatten). Cap at the same budget the
        // block renderer uses; deeper items are dropped, matching the
        // flatten-at-depth behaviour of `render`.
        if depth > 200 {
            return;
        }
        let ordered = &*self.doc.nodes[id].tag == "ol";
        let mut counter: usize = self
            .doc
            .attr(id, "start")
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(1);
        // <ol type="a|A|i|I"> controls the marker; default (or "1") is
        // decimal. Case matters: "a"/"i" are lowercase, "A"/"I" uppercase.
        // Without this, list numbering renders as 1.2.3. always.
        let otype = self.doc.attr(id, "type").unwrap_or("1").trim().to_string();
        let lower = otype.to_ascii_lowercase();
        for &c in &self.doc.nodes[id].children {
            let ctag = self.doc.nodes[c].tag.clone();
            if &*ctag == "li" {
                let marker = if ordered {
                    match lower.as_str() {
                        "a" => {
                            let s = to_alpha(counter);
                            if otype == "A" {
                                format!("{}. ", s.to_uppercase())
                            } else {
                                format!("{}. ", s)
                            }
                        }
                        "i" => match to_roman(counter) {
                            Some(r) => {
                                if otype == "I" {
                                    format!("{}. ", r.to_uppercase())
                                } else {
                                    format!("{}. ", r.to_lowercase())
                                }
                            }
                            None => format!("{}. ", counter),
                        },
                        _ => format!("{}. ", counter),
                    }
                } else {
                    "- ".to_string()
                };
                counter += 1;
                self.render_list_item(c, out, depth + 1, marker, indent);
            } else if &*ctag == "ul" || &*ctag == "ol" {
                self.render_list(c, out, depth + 1, indent + 1);
            } else if !self.skip(c) {
                let mut cur = String::new();
                self.render(c, out, &mut cur, depth + 1);
                Self::flush(&mut cur, out);
            }
        }
    }

    fn render_list_item(
        &mut self,
        id: usize,
        out: &mut Vec<String>,
        depth: usize,
        marker: String,
        indent: usize,
    ) {
        let pad = "  ".repeat(indent);
        let mut lines: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut nested: Vec<usize> = Vec::new();
        for &c in &self.doc.nodes[id].children {
            let ct = self.doc.nodes[c].tag.clone();
            if &*ct == "ul" || &*ct == "ol" {
                nested.push(c);
            } else {
                self.render(c, &mut lines, &mut cur, depth + 1);
            }
        }
        Self::flush(&mut cur, &mut lines);
        // An <li> holding only a nested list has no own lines; its nested
        // items must still render (previously dropped entirely).
        for (i, line) in lines.iter().enumerate() {
            if i == 0 {
                out.push(format!("{}{}{}", pad, marker, line));
            } else {
                out.push(format!("{}  {}", pad, line));
            }
        }
        for n in nested {
            self.render_list(n, out, depth + 1, indent + 1);
        }
    }

    fn render_table(&mut self, id: usize, out: &mut Vec<String>) {
        self.tables += 1;
        let mut rows_cells: Vec<Vec<String>> = Vec::new();
        // collect rows in document order without descending into nested tables
        let mut rows: Vec<usize> = Vec::new();
        let mut stack: Vec<usize> = self.doc.nodes[id].children.iter().rev().cloned().collect();
        while let Some(x) = stack.pop() {
            let t = &self.doc.nodes[x].tag;
            if &**t == "tr" {
                rows.push(x);
            } else if &**t != "table" {
                for &c in self.doc.nodes[x].children.iter().rev() {
                    stack.push(c);
                }
            }
        }
        // Rowspan carry: column -> (rows remaining after this row, text).
        // Carried cells are re-emitted in each spanned row so TSV/JSON
        // rows stay rectangular.
        let mut carry: std::collections::HashMap<usize, (usize, String)> =
            std::collections::HashMap::new();
        for &row in rows.iter() {
            let mut cells: Vec<String> = Vec::new();
            let mut all_th = true;
            let mut col = 0usize;
            let active: Vec<usize> = carry.keys().cloned().collect();
            for &cell in &self.doc.nodes[row].children {
                let ct = self.doc.nodes[cell].tag.clone();
                if &*ct == "td" || &*ct == "th" {
                    if &*ct == "td" {
                        all_th = false;
                    }
                    while let Some((_, carried)) = carry.get(&col) {
                        cells.push(carried.clone());
                        col += 1;
                    }
                    let t = self.inline_children(cell).replace('|', "/");
                    let span: usize = doc_colspan(self.doc, cell);
                    let rspan: usize = doc_rowspan(self.doc, cell, rows.len());
                    for _ in 0..span {
                        cells.push(t.clone());
                        if rspan > 1 {
                            carry.insert(col, (rspan - 1, t.clone()));
                        }
                        col += 1;
                    }
                }
            }
            while let Some((_, carried)) = carry.get(&col) {
                cells.push(carried.clone());
                col += 1;
            }
            for c in &active {
                if let Some(e) = carry.get_mut(c) {
                    e.0 = e.0.saturating_sub(1);
                }
            }
            carry.retain(|_, (n, _)| *n > 0);
            if cells.iter().all(|c| c.is_empty()) {
                continue;
            }
            let is_first = rows_cells.is_empty();
            rows_cells.push(cells.clone());
            out.push(format!("| {} |", cells.join(" | ")));
            if is_first && all_th {
                let sep: Vec<&str> = cells.iter().map(|_| "---").collect();
                out.push(format!("| {} |", sep.join(" | ")));
            }
        }
        if !rows_cells.is_empty() {
            self.tables_data.push(rows_cells);
        }
    }
}

fn doc_rowspan(doc: &Document, cell: usize, total_rows: usize) -> usize {
    doc.attr(cell, "rowspan")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| if n == 0 { total_rows } else { n.clamp(1, 100) })
        .unwrap_or(1)
}

fn doc_colspan(doc: &Document, cell: usize) -> usize {
    doc.attr(cell, "colspan")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 20))
        .unwrap_or(1)
}

/// 1 -> "a", 26 -> "z", 27 -> "aa", 52 -> "az". Capped at a sane width so
/// pathological values don't produce huge strings; beyond the cap, falls
/// back to the decimal form.
fn to_alpha(n: usize) -> String {
    if n == 0 {
        return "a".to_string();
    }
    // 1-based bijective base-26 (like spreadsheet columns).
    let mut buf = [0u8; 8];
    let mut x = n;
    let mut i = 0;
    while x > 0 && i < buf.len() {
        x -= 1;
        buf[i] = b'a' + (x % 26) as u8;
        x /= 26;
        i += 1;
    }
    if i > buf.len() {
        return n.to_string();
    }
    let mut out = String::with_capacity(i);
    for k in (0..i).rev() {
        out.push(buf[k] as char);
    }
    out
}

/// 1 -> "I", 4 -> "IV", 3999 -> "MMMCMXCIX". Returns None past 3999.
fn to_roman(n: usize) -> Option<String> {
    const VAL: [(usize, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    if n == 0 || n > 3999 {
        return None;
    }
    let mut out = String::new();
    let mut x = n;
    for (v, sym) in VAL {
        while x >= v {
            out.push_str(sym);
            x -= v;
        }
    }
    Some(out)
}

fn squeeze(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_ws = true;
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

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn choose_main(
    doc: &Document,
    stats: &[Stats],
    body: usize,
    full: bool,
    style_rules: &[String],
    parents: &[usize],
) -> (usize, String) {
    if full {
        return (body, "body(full)".to_string());
    }
    let mut best: Option<(usize, f64)> = None;
    // (node, ancestor_blocked): a candidate inside a skipped subtree (nav,
    // footer, script, hidden widget...) would render empty, because the
    // renderer skips that whole subtree — never pick one.
    let mut stack: Vec<(usize, bool)> = vec![(body, false)];
    while let Some((id, ancestor_blocked)) = stack.pop() {
        let node = &doc.nodes[id];
        let role_main = doc
            .attr(id, "role")
            .and_then(|v| v.split_whitespace().next())
            .map(|t| t.eq_ignore_ascii_case("main"))
            .unwrap_or(false);
        let candidate = role_main || matches!(&*node.tag, "main" | "article" | "section" | "div");
        let blocked = ancestor_blocked
            || is_skip_tag(&node.tag)
            || is_soft_skip_tag(&node.tag)
            || has_skip_role(doc, id, false)
            || style_rule_hidden(doc, id, style_rules, parents)
            || (stats[id].text_len < 2000 && boilerplate_hint(doc, id));
        if candidate && !blocked {
            let st = &stats[id];
            let substantive = st.text_len.saturating_sub(st.link_len);
            if substantive >= 80 {
                let density = substantive as f64 / (st.text_len as f64 + 1.0);
                let mut score = substantive as f64 * (0.25 + density)
                    + st.p_count as f64 * 300.0
                    + st.heading_count as f64 * 150.0;
                match &*node.tag {
                    "article" => score += 400.0,
                    "main" => score += 500.0,
                    "section" => score += 100.0,
                    _ => {}
                }
                if role_main {
                    score += 500.0;
                }
                if best.map(|(_, bs)| score > bs).unwrap_or(true) {
                    best = Some((id, score));
                }
            }
        }
        if blocked && id != body {
            continue; // renderer will skip this subtree entirely
        }
        for &c in node.children.iter().rev() {
            stack.push((c, blocked));
        }
    }
    match best {
        Some((id, score)) if stats[id].text_len >= 200 => {
            let n = &doc.nodes[id];
            let idattr = doc.attr(id, "id").unwrap_or("");
            let class = doc.attr(id, "class").unwrap_or("");
            let desc = if idattr.is_empty() {
                format!(
                    "{} {} score={:.0} text={}",
                    n.tag,
                    truncate_chars(&collapse_ws(class), 40),
                    score,
                    stats[id].text_len
                )
            } else {
                format!(
                    "{}#{} {} score={:.0} text={}",
                    n.tag,
                    idattr,
                    truncate_chars(&collapse_ws(class), 40),
                    score,
                    stats[id].text_len
                )
            };
            (id, desc.trim().to_string())
        }
        _ => (body, "body(fallback)".to_string()),
    }
}

// ---------------------------------------------------------------- controls

#[derive(Debug, Clone)]
struct FormCtx {
    action: Option<String>,
    method: String,
    index: usize,
    enctype: String,
}

/// Every anchor href in the document — including nav/header/footer chrome
/// that page extraction deliberately ignores in main-content mode —
/// resolved against the page base, fragment-stripped and de-duplicated
/// (first-seen order kept). Used by `crawl` for site discovery.
/// Every anchor in the document as (absolute url, anchor text), deduped
/// by url (first text wins). Used by crawl for link scoring.
pub fn all_anchor_links(doc: &Document, final_url: &str) -> Vec<(String, String)> {
    let base = match &doc.base_href {
        Some(b) => resolve_url(final_url, b),
        None => final_url.to_string(),
    };
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stack: Vec<usize> = vec![0];
    while let Some(id) = stack.pop() {
        let node = &doc.nodes[id];
        let tag = &*node.tag;
        if matches!(tag, "script" | "style" | "template" | "noscript") {
            continue;
        }
        if tag == "a" {
            if let Some(href) = doc.attr(id, "href") {
                let href = href.trim();
                if !href.is_empty() && !href.starts_with('#') {
                    let abs = resolve_url(&base, href);
                    let abs = abs.split('#').next().unwrap_or(&abs).to_string();
                    if seen.insert(abs.clone()) {
                        let text: String = collapse_ws(&doc.subtree_text(id, 6))
                            .trim()
                            .chars()
                            .take(80)
                            .collect();
                        out.push((abs, text));
                    }
                }
            }
        }
        for &c in node.children.iter().rev() {
            stack.push(c);
        }
    }
    out
}

fn collect_controls(doc: &Document, final_url: &str, base: &str) -> Vec<Control> {
    // label-for map
    let mut for_labels: HashMap<String, String> = HashMap::new();
    for (i, n) in doc.nodes.iter().enumerate() {
        if &*n.tag == "label" {
            if let Some(f) = doc.attr(i, "for") {
                for_labels.insert(f.to_string(), collapse_ws(&doc.subtree_text(i, 32)));
            }
        }
    }

    let mut controls: Vec<Control> = Vec::new();
    let mut next_form_index = 0usize;

    #[allow(clippy::too_many_arguments)]
    fn visit(
        doc: &Document,
        id: usize,
        form: Option<Rc<FormCtx>>,
        base: &str,
        for_labels: &HashMap<String, String>,
        out: &mut Vec<Control>,
        next_form_index: &mut usize,
        depth: usize,
    ) {
        // Recursion guard: deeply nested markup would otherwise overflow the
        // stack (the parser allows up to MAX_DEPTH=512 nested elements, and
        // each `visit` frame is large). Cap at the same 200 budget the
        // renderers use; controls nested deeper than that are not collected,
        // which no realistic form requires.
        if depth > 200 {
            return;
        }
        let node = &doc.nodes[id];
        let tag_rc = node.tag.clone();
        let tag: &str = &tag_rc;
        if tag == "template" {
            return; // inert content: controls inside <template> are not live
        }
        let mut form_ctx = form;
        if tag == "form" && form_ctx.is_none() {
            let action = doc.attr(id, "action").map(|a| resolve_url(base, a));
            let method = doc
                .attr(id, "method")
                .map(|m| m.to_ascii_lowercase())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "get".to_string());
            let enctype = doc
                .attr(id, "enctype")
                .map(|e| e.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let index = *next_form_index;
            *next_form_index += 1;
            form_ctx = Some(Rc::new(FormCtx {
                action,
                method,
                index,
                enctype,
            }));
        }
        // NOTE: hidden inputs ARE collected (kind == "hidden"): forms need
        // them for submission (CSRF tokens etc.). Their values are masked
        // in JSON/REPL output (see render_output), never in submissions.
        macro_rules! make {
            ($kind:expr, $name:expr, $label:expr, $value:expr, $checked:expr, $options:expr) => {{
                let (action, method, form_index, enctype) = match &form_ctx {
                    Some(f) => (
                        f.action.clone(),
                        f.method.clone(),
                        Some(f.index),
                        f.enctype.clone(),
                    ),
                    None => (None, "get".to_string(), None, String::new()),
                };
                let cid = format!("C{}", out.len() + 1);
                out.push(Control {
                    id: cid,
                    kind: $kind,
                    name: $name,
                    label: $label,
                    value: $value,
                    checked: $checked,
                    options: $options,
                    action,
                    method,
                    form_index,
                    enctype,
                });
            }};
        }
        match tag {
            "input" => {
                let kind = doc.attr(id, "type").unwrap_or("text").to_ascii_lowercase();
                let name = doc.attr(id, "name").unwrap_or("").to_string();
                let idattr = doc.attr(id, "id").unwrap_or("");
                let label = if kind == "hidden" {
                    name.clone()
                } else {
                    doc.attr(id, "aria-label")
                        .or_else(|| for_labels.get(idattr).map(|s| s.as_str()))
                        .or_else(|| doc.attr(id, "placeholder"))
                        .or_else(|| {
                            doc.attr(id, "value")
                                .filter(|_| matches!(kind.as_str(), "submit" | "button" | "reset"))
                        })
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| name.clone())
                };
                let value = doc.attr(id, "value").unwrap_or("").to_string();
                let checked = doc.has_attr(id, "checked");
                make!(kind, name, label, value, checked, Vec::new());
            }
            "button" => {
                let kind = doc
                    .attr(id, "type")
                    .unwrap_or("submit")
                    .to_ascii_lowercase();
                let name = doc.attr(id, "name").unwrap_or("").to_string();
                let text = collapse_ws(&doc.subtree_text(id, 32));
                let label = doc
                    .attr(id, "aria-label")
                    .map(|s| s.to_string())
                    .unwrap_or(text);
                let value = doc.attr(id, "value").unwrap_or("").to_string();
                make!(kind, name, label, value, false, Vec::new());
            }
            "select" => {
                let name = doc.attr(id, "name").unwrap_or("").to_string();
                let idattr = doc.attr(id, "id").unwrap_or("");
                let label = doc
                    .attr(id, "aria-label")
                    .or_else(|| for_labels.get(idattr).map(|s| s.as_str()))
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| name.clone());
                let mut options: Vec<String> = Vec::new();
                let mut value = String::new();
                let mut stack: Vec<usize> = doc.nodes[id].children.iter().rev().cloned().collect();
                while let Some(x) = stack.pop() {
                    if &*doc.nodes[x].tag == "option" {
                        let lab = collapse_ws(&doc.subtree_text(x, 8));
                        let v = doc.attr(x, "value").unwrap_or("").to_string();
                        if doc.has_attr(x, "selected") {
                            value = if v.is_empty() { lab.clone() } else { v.clone() };
                        }
                        if v.is_empty() || v == lab {
                            options.push(lab);
                        } else {
                            options.push(format!("{}={}", v, lab));
                        }
                    } else {
                        for &c in doc.nodes[x].children.iter().rev() {
                            stack.push(c);
                        }
                    }
                }
                if value.is_empty() {
                    if let Some(first) = options.first() {
                        value = first.split('=').next().unwrap_or(first).to_string();
                    }
                }
                make!("select".to_string(), name, label, value, false, options);
            }
            "textarea" => {
                let name = doc.attr(id, "name").unwrap_or("").to_string();
                let idattr = doc.attr(id, "id").unwrap_or("");
                let label = doc
                    .attr(id, "aria-label")
                    .or_else(|| for_labels.get(idattr).map(|s| s.as_str()))
                    .or_else(|| doc.attr(id, "placeholder"))
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| name.clone());
                let value = doc.subtree_text(id, 16);
                make!(
                    "textarea".to_string(),
                    name,
                    label,
                    value,
                    false,
                    Vec::new()
                );
            }
            _ => {}
        }
        for &c in &doc.nodes[id].children {
            visit(
                doc,
                c,
                form_ctx.clone(),
                base,
                for_labels,
                out,
                next_form_index,
                depth + 1,
            );
        }
    }

    visit(
        doc,
        0,
        None,
        base,
        &for_labels,
        &mut controls,
        &mut next_form_index,
        0,
    );
    let _ = final_url;
    controls
}

// ---------------------------------------------------------------- page assembly

pub fn looks_like_feed(body: &str) -> bool {
    let head: String = body
        .chars()
        .take(4096)
        .collect::<String>()
        .to_ascii_lowercase();
    head.contains("<rss")
        || head.contains("<feed")
        || head.contains("<rdf")
        || (head.contains("<?xml")
            && (head.contains("<channel") || head.contains("<entry") || head.contains("<item")))
}

fn feed_node_text(doc: &Document, id: usize) -> String {
    let mut out = String::new();
    let mut stack: Vec<usize> = vec![id];
    while let Some(nid) = stack.pop() {
        let node = &doc.nodes[nid];
        if &*node.tag == "#text" {
            out.push_str(&node.text);
            out.push(' ');
        } else {
            for &c in node.children.iter().rev() {
                stack.push(c);
            }
        }
    }
    collapse_ws(&out).trim().to_string()
}

fn feed_child(doc: &Document, item: usize, tags: &[&str]) -> Option<usize> {
    doc.nodes[item]
        .children
        .iter()
        .copied()
        .find(|&c| tags.iter().any(|t| *t == &*doc.nodes[c].tag))
}

/// RSS/Atom extraction: feed title + up to 50 items (title, link ref,
/// summary) as lean markdown with resolvable [L#] refs.
pub fn extract_feed(doc: &Document, final_url: &str) -> Page {
    let mut feed_title = String::new();
    let mut items: Vec<usize> = Vec::new();
    let mut stack: Vec<usize> = vec![0];
    while let Some(id) = stack.pop() {
        let node = &doc.nodes[id];
        let tag = &*node.tag;
        if tag == "channel" && feed_title.is_empty() {
            if let Some(tc) = feed_child(doc, id, &["title"]) {
                feed_title = feed_node_text(doc, tc);
            }
        }
        if tag == "feed" && feed_title.is_empty() {
            if let Some(tc) = feed_child(doc, id, &["title"]) {
                feed_title = feed_node_text(doc, tc);
            }
        }
        if tag == "item" || tag == "entry" {
            items.push(id);
        }
        for &c in node.children.iter().rev() {
            stack.push(c);
        }
    }
    let mut links: Vec<LinkRef> = Vec::new();
    let mut outline: Vec<OutlineItem> = Vec::new();
    let mut md = String::new();
    for item in items.into_iter().take(50) {
        let title = feed_child(doc, item, &["title"])
            .map(|c| feed_node_text(doc, c))
            .unwrap_or_default();
        let title = if title.is_empty() {
            "(untitled)".to_string()
        } else {
            title
        };
        let mut url = String::new();
        if let Some(lc) = feed_child(doc, item, &["link"]) {
            if let Some(h) = doc.attr(lc, "href") {
                if !h.trim().is_empty() {
                    url = resolve_url(final_url, h.trim());
                }
            }
            if url.is_empty() {
                let mut txt = feed_node_text(doc, lc);
                if txt.is_empty() {
                    // RSS <link>text</link>: the HTML parser treats <link>
                    // as void, so the URL text lands in the next sibling.
                    let sibs = &doc.nodes[item].children;
                    if let Some(pos) = sibs.iter().position(|&c| c == lc) {
                        if let Some(&nx) = sibs.get(pos + 1) {
                            if &*doc.nodes[nx].tag == "#text" {
                                txt = doc.nodes[nx].text.trim().to_string();
                            }
                        }
                    }
                }
                if txt.starts_with("http") {
                    url = resolve_url(final_url, &txt);
                }
            }
        }
        let summary = ["description", "summary", "content"]
            .iter()
            .filter_map(|tg| feed_child(doc, item, &[*tg]).map(|c| feed_node_text(doc, c)))
            .find(|s| !s.is_empty())
            .map(|s| truncate_chars(&s, 400))
            .unwrap_or_default();
        md.push_str(&format!("## {}", title));
        if !url.is_empty() {
            let id = format!("L{}", links.len() + 1);
            links.push(LinkRef {
                id: id.clone(),
                text: truncate_chars(&title, 120),
                url,
            });
            md.push_str(&format!(" [{}]", id));
        }
        md.push('\n');
        if !summary.is_empty() {
            md.push_str(&summary);
            md.push('\n');
        }
        md.push('\n');
        outline.push(OutlineItem {
            level: 2,
            text: title,
        });
    }
    let markdown = md.trim_end().to_string();
    Page {
        title: feed_title,
        description: String::new(),
        plain: String::new(), // lazy: computed at render (--text only)
        markdown,
        outline,
        links,
        controls: Vec::new(),
        main_tag: "feed".to_string(),
        dropped_dup_lines: 0,
        tables: 0,
        structured: String::new(),
        tables_data: Vec::new(),
    }
}

/// All decoded string values in a JSON-ish text, in order (escape-aware,
/// no JSON parser dependency). Used to mine embedded app state.
fn json_string_values(s: &str) -> Vec<String> {
    let b = s.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] != b'"' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let mut cur = String::new();
        let mut ok = false;
        while j < b.len() {
            while j < b.len() && !s.is_char_boundary(j) {
                j += 1;
            }
            if j >= b.len() {
                break;
            }
            match b[j] {
                b'\\' => {
                    if j + 1 >= b.len() {
                        break;
                    }
                    match b[j + 1] {
                        b'n' => {
                            cur.push('\n');
                            j += 2;
                        }
                        b't' => {
                            cur.push('\t');
                            j += 2;
                        }
                        b'r' => {
                            cur.push('\r');
                            j += 2;
                        }
                        b'"' => {
                            cur.push('"');
                            j += 2;
                        }
                        b'\\' => {
                            cur.push('\\');
                            j += 2;
                        }
                        b'/' => {
                            cur.push('/');
                            j += 2;
                        }
                        b'u' if j + 5 < b.len() => {
                            if let Some(hex) = s.get(j + 2..j + 6) {
                                if let Ok(cp) = u32::from_str_radix(hex, 16) {
                                    if let Some(c) = char::from_u32(cp) {
                                        cur.push(c);
                                    }
                                }
                            }
                            j += 6;
                        }
                        other => {
                            cur.push(other as char);
                            j += 2;
                        }
                    }
                }
                b'"' => {
                    ok = true;
                    j += 1;
                    break;
                }
                _ => {
                    let ch = s[j..].chars().next().unwrap_or(' ');
                    cur.push(ch);
                    j += ch.len_utf8();
                }
            }
        }
        if ok {
            out.push(cur);
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

fn prose_enough(s: &str, min_chars: usize) -> bool {
    let chars = s.chars().count();
    if chars < min_chars || !s.contains(' ') {
        return false;
    }
    let letters = s.chars().filter(|c| c.is_alphabetic()).count();
    letters * 5 >= chars * 2
}

fn looks_like_prose(s: &str) -> bool {
    prose_enough(s, 70)
}

/// Decode one JS double-quoted string literal starting at `start`
/// (s[start] must be '"'). Returns (value, index just past the closing
/// quote).
fn js_string_at(s: &str, start: usize) -> Option<(String, usize)> {
    let b = s.as_bytes();
    if b.get(start) != Some(&b'"') {
        return None;
    }
    let mut cur = String::new();
    let mut j = start + 1;
    while j < b.len() {
        while j < b.len() && !s.is_char_boundary(j) {
            j += 1;
        }
        if j >= b.len() {
            break;
        }
        match b[j] {
            b'\\' => {
                let n = *b.get(j + 1)?;
                match n {
                    b'n' => {
                        cur.push('\n');
                        j += 2;
                    }
                    b't' => {
                        cur.push('\t');
                        j += 2;
                    }
                    b'r' => {
                        cur.push('\r');
                        j += 2;
                    }
                    b'"' => {
                        cur.push('"');
                        j += 2;
                    }
                    b'\\' => {
                        cur.push('\\');
                        j += 2;
                    }
                    b'/' => {
                        cur.push('/');
                        j += 2;
                    }
                    b'u' if j + 5 < b.len() => {
                        if let Some(hex) = s.get(j + 2..j + 6) {
                            if let Ok(cp) = u32::from_str_radix(hex, 16) {
                                if let Some(c) = char::from_u32(cp) {
                                    cur.push(c);
                                }
                            }
                        }
                        j += 6;
                    }
                    other => {
                        cur.push(other as char);
                        j += 2;
                    }
                }
            }
            b'"' => return Some((cur, j + 1)),
            _ => {
                let ch = s[j..].chars().next()?;
                cur.push(ch);
                j += ch.len_utf8();
            }
        }
    }
    None
}

/// Next.js App Router streams its RSC payload as
/// `self.__next_f.push([1,"...escaped JSON..."])` script chunks. Unescape
/// each payload string one level so the normal string miner can see the
/// JSON (and its text values) inside.
fn flight_strings(s: &str) -> Vec<String> {
    let needle = "__next_f.push(";
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while let Some(pos) = s[i..].find(needle) {
        let from = i + pos + needle.len();
        match s[from..].find('"') {
            Some(q) => {
                if let Some((val, end)) = js_string_at(s, from + q) {
                    out.extend(json_string_values(&val));
                    i = end;
                } else {
                    i = from + q + 1;
                }
            }
            None => break,
        }
    }
    out
}

fn add_embedded_para(
    raw: &str,
    paras: &mut Vec<String>,
    seen: &mut HashSet<String>,
    total: &mut usize,
) {
    for part in raw.split("\n\n") {
        let p = collapse_ws(part).trim().to_string();
        if p.chars().count() < 40 || seen.contains(&p) {
            continue;
        }
        seen.insert(p.clone());
        *total += p.chars().count();
        paras.push(p);
        if paras.len() >= 40 || *total > 80_000 {
            return;
        }
    }
}

// ------------------------------------------------------------ JSON-LD structured data

#[derive(Debug, Clone)]
pub(crate) enum JVal {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<JVal>),
    Obj(Vec<(String, JVal)>),
}

fn j_skip_ws(c: &[char], i: &mut usize) {
    while *i < c.len() && c[*i].is_whitespace() {
        *i += 1;
    }
}

fn j_parse_string(c: &[char], i: &mut usize) -> Option<String> {
    if c.get(*i) != Some(&'"') {
        return None;
    }
    *i += 1;
    let mut out = String::new();
    while *i < c.len() {
        let ch = c[*i];
        *i += 1;
        match ch {
            '"' => return Some(out),
            '\\' => {
                let e = *c.get(*i)?;
                *i += 1;
                match e {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex: String = c.get(*i..*i + 4)?.iter().collect();
                        let mut code = u32::from_str_radix(&hex, 16).ok()?;
                        *i += 4;
                        if (0xD800..0xDC00).contains(&code)
                            && c.get(*i) == Some(&'\\')
                            && c.get(*i + 1) == Some(&'u')
                        {
                            if let Some(hex2) =
                                c.get(*i + 2..*i + 6).map(|h| h.iter().collect::<String>())
                            {
                                if let Ok(low) = u32::from_str_radix(&hex2, 16) {
                                    if (0xDC00..0xE000).contains(&low) {
                                        code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                        *i += 6;
                                    }
                                }
                            }
                        }
                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                    }
                    other => out.push(other),
                }
            }
            _ => out.push(ch),
        }
    }
    None
}

fn j_expect(c: &[char], i: &mut usize, lit: &str) -> Option<()> {
    for lc in lit.chars() {
        if c.get(*i) != Some(&lc) {
            return None;
        }
        *i += 1;
    }
    Some(())
}

fn j_parse_value(c: &[char], i: &mut usize, depth: usize) -> Option<JVal> {
    // Hostile/deeply-nested JSON-LD must not overflow the stack (parser,
    // writer, and JVal drop all recurse); real-world JSON-LD is shallow.
    if depth > 200 {
        return None;
    }
    j_skip_ws(c, i);
    match *c.get(*i)? {
        '{' => {
            *i += 1;
            let mut obj: Vec<(String, JVal)> = Vec::new();
            j_skip_ws(c, i);
            if c.get(*i) == Some(&'}') {
                *i += 1;
                return Some(JVal::Obj(obj));
            }
            loop {
                j_skip_ws(c, i);
                let key = j_parse_string(c, i)?;
                j_skip_ws(c, i);
                if c.get(*i) != Some(&':') {
                    return None;
                }
                *i += 1;
                let val = j_parse_value(c, i, depth + 1)?;
                obj.push((key, val));
                j_skip_ws(c, i);
                match c.get(*i) {
                    Some(',') => {
                        *i += 1;
                    }
                    Some('}') => {
                        *i += 1;
                        break;
                    }
                    _ => return None,
                }
            }
            Some(JVal::Obj(obj))
        }
        '[' => {
            *i += 1;
            let mut arr: Vec<JVal> = Vec::new();
            j_skip_ws(c, i);
            if c.get(*i) == Some(&']') {
                *i += 1;
                return Some(JVal::Arr(arr));
            }
            loop {
                arr.push(j_parse_value(c, i, depth + 1)?);
                j_skip_ws(c, i);
                match c.get(*i) {
                    Some(',') => {
                        *i += 1;
                    }
                    Some(']') => {
                        *i += 1;
                        break;
                    }
                    _ => return None,
                }
            }
            Some(JVal::Arr(arr))
        }
        '"' => Some(JVal::Str(j_parse_string(c, i)?)),
        't' => {
            j_expect(c, i, "true")?;
            Some(JVal::Bool(true))
        }
        'f' => {
            j_expect(c, i, "false")?;
            Some(JVal::Bool(false))
        }
        'n' => {
            j_expect(c, i, "null")?;
            Some(JVal::Null)
        }
        '-' | '0'..='9' => {
            let start = *i;
            while *i < c.len() && matches!(c[*i], '-' | '+' | '.' | 'e' | 'E' | '0'..='9') {
                *i += 1;
            }
            Some(JVal::Num(c[start..*i].iter().collect()))
        }
        _ => None,
    }
}

/// Minimal JSON parser for JSON-LD blocks (lenient: trailing content is
/// ignored, invalid escapes pass through literally).
fn parse_json(s: &str) -> Option<JVal> {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    j_parse_value(&chars, &mut i, 0)
}

/// Strict variant for API request bodies (serve mode): the whole input
/// must be exactly one JSON value (trailing whitespace allowed). The
/// structural parser already rejects repeated/trailing commas and
/// missing colons; this adds the end-of-input check so a body like
/// `{"url":"x"} garbage` cannot smuggle a second document past.
pub(crate) fn parse_json_strict(s: &str) -> Option<JVal> {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    let v = j_parse_value(&chars, &mut i, 0)?;
    j_skip_ws(&chars, &mut i);
    if i == chars.len() {
        Some(v)
    } else {
        None
    }
}

fn jval_write(v: &JVal, out: &mut String) {
    match v {
        JVal::Null => out.push_str("null"),
        JVal::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JVal::Num(n) => out.push_str(n),
        JVal::Str(s) => out.push_str(&crate::util::json_str(s)),
        JVal::Arr(a) => {
            out.push('[');
            for (k, x) in a.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                jval_write(x, out);
            }
            out.push(']');
        }
        JVal::Obj(o) => {
            out.push('{');
            for (k, (key, val)) in o.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                out.push_str(&crate::util::json_str(key));
                out.push(':');
                jval_write(val, out);
            }
            out.push('}');
        }
    }
}

fn jget<'a>(v: &'a JVal, key: &str) -> Option<&'a JVal> {
    match v {
        JVal::Obj(o) => o.iter().find(|(k, _)| k == key).map(|(_, val)| val),
        _ => None,
    }
}

fn jstr(v: &JVal) -> Option<&str> {
    match v {
        JVal::Str(s) => Some(s),
        _ => None,
    }
}

/// A value's display name: the string itself, or an object's "name".
fn jname(v: &JVal) -> Option<String> {
    match v {
        JVal::Str(s) => Some(s.clone()),
        JVal::Obj(_) => jget(v, "name").and_then(jstr).map(|s| s.to_string()),
        _ => None,
    }
}

fn jaddr(v: &JVal) -> Option<String> {
    match v {
        JVal::Str(s) => Some(s.clone()),
        JVal::Obj(_) => {
            let mut parts: Vec<String> = Vec::new();
            for k in [
                "name",
                "streetAddress",
                "addressLocality",
                "addressRegion",
                "postalCode",
                "addressCountry",
            ] {
                if let Some(s) = jget(v, k).and_then(jstr) {
                    if !s.is_empty() {
                        parts.push(s.to_string());
                    }
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(", "))
            }
        }
        _ => None,
    }
}

fn jpush_str(fields: &mut Vec<(String, JVal)>, key: &str, v: &JVal) {
    if fields.iter().any(|(k, _)| k == key) {
        return;
    }
    if let Some(s) = jstr(v) {
        if !s.is_empty() {
            fields.push((key.to_string(), JVal::Str(s.to_string())));
        }
    }
}

fn jpush_name(fields: &mut Vec<(String, JVal)>, key: &str, v: &JVal) {
    if fields.iter().any(|(k, _)| k == key) {
        return;
    }
    if let Some(n) = jname(v) {
        if !n.is_empty() {
            fields.push((key.to_string(), JVal::Str(n)));
        }
    }
}

/// Copy remaining scalar fields of an entity (generic @type fallback and
/// top-up for the typed builders): strings/numbers/bools as-is, objects
/// with a "name" as that name, short scalar arrays as-is. Keys already
/// present win; capped to keep output bounded.
fn jgeneric(v: &JVal, fields: &mut Vec<(String, JVal)>) {
    if let JVal::Obj(o) = v {
        for (k, val) in o {
            if fields.len() >= 24 {
                break;
            }
            if matches!(k.as_str(), "@context" | "@id" | "@type") {
                continue;
            }
            if fields.iter().any(|ek| &ek.0 == k) {
                continue;
            }
            match val {
                JVal::Str(_) | JVal::Num(_) | JVal::Bool(_) => {
                    fields.push((k.clone(), val.clone()))
                }
                JVal::Obj(_) => {
                    if let Some(n) = jname(val) {
                        fields.push((k.clone(), JVal::Str(n)));
                    }
                }
                JVal::Arr(a)
                    if a.len() <= 8
                        && a.iter().all(|x| matches!(x, JVal::Str(_) | JVal::Num(_))) =>
                {
                    fields.push((k.clone(), val.clone()));
                }
                _ => {}
            }
        }
    }
}

/// Normalize one schema.org entity into a compact typed record. Returns
/// None when nothing beyond the type would be emitted.
fn structured_record(v: &JVal) -> Option<JVal> {
    let ty = match jget(v, "@type") {
        Some(JVal::Str(s)) => s.clone(),
        Some(JVal::Arr(a)) => a.iter().find_map(jstr)?.to_string(),
        _ => return None,
    };
    let mut fields: Vec<(String, JVal)> = vec![("type".to_string(), JVal::Str(ty.clone()))];
    match ty.as_str() {
        "FAQPage" => {
            let mut qa: Vec<JVal> = Vec::new();
            if let Some(JVal::Arr(items)) = jget(v, "mainEntity") {
                for it in items {
                    let q = jget(it, "name").and_then(jstr).unwrap_or("");
                    let a = match jget(it, "acceptedAnswer") {
                        Some(ans @ JVal::Obj(_)) => jget(ans, "text").and_then(jstr).unwrap_or(""),
                        Some(JVal::Str(s)) => s.as_str(),
                        _ => "",
                    };
                    if !q.is_empty() {
                        qa.push(JVal::Obj(vec![
                            ("q".to_string(), JVal::Str(q.to_string())),
                            ("a".to_string(), JVal::Str(a.to_string())),
                        ]));
                    }
                }
            }
            if !qa.is_empty() {
                fields.push(("questions".to_string(), JVal::Arr(qa)));
            }
        }
        "Article" | "NewsArticle" | "BlogPosting" | "Report" | "ScholarlyArticle" => {
            if let Some(h) = jget(v, "headline").and_then(jstr) {
                fields.push(("headline".to_string(), JVal::Str(h.to_string())));
            }
            if let Some(auth) = jget(v, "author") {
                match auth {
                    JVal::Arr(a) => {
                        if let Some(n) = a.first().and_then(jname) {
                            fields.push(("author".to_string(), JVal::Str(n)));
                        }
                    }
                    other => jpush_name(&mut fields, "author", other),
                }
            }
            for k in [
                "datePublished",
                "dateModified",
                "description",
                "url",
                "inLanguage",
            ] {
                if let Some(val) = jget(v, k) {
                    jpush_str(&mut fields, k, val);
                }
            }
            if let Some(pubv) = jget(v, "publisher") {
                jpush_name(&mut fields, "publisher", pubv);
            }
            if let Some(body) = jget(v, "articleBody").and_then(jstr) {
                fields.push((
                    "articleBody".to_string(),
                    JVal::Str(truncate_chars(body, 1500)),
                ));
            }
        }
        "Product" => {
            if let Some(val) = jget(v, "name") {
                jpush_str(&mut fields, "name", val);
            }
            if let Some(val) = jget(v, "description") {
                jpush_str(&mut fields, "description", val);
            }
            if let Some(val) = jget(v, "brand") {
                jpush_name(&mut fields, "brand", val);
            }
            let offers = match jget(v, "offers") {
                Some(JVal::Arr(a)) => a.first(),
                Some(o @ JVal::Obj(_)) => Some(o),
                _ => None,
            };
            if let Some(off) = offers {
                let mut of: Vec<(String, JVal)> = Vec::new();
                for k in ["price", "priceCurrency", "availability", "url"] {
                    if let Some(val) = jget(off, k) {
                        match val {
                            JVal::Str(s) => of.push((k.to_string(), JVal::Str(s.clone()))),
                            JVal::Num(n) => of.push((k.to_string(), JVal::Num(n.clone()))),
                            _ => {}
                        }
                    }
                }
                if !of.is_empty() {
                    fields.push(("offers".to_string(), JVal::Obj(of)));
                }
            }
            if let Some(rating) = jget(v, "aggregateRating") {
                let mut rf: Vec<(String, JVal)> = Vec::new();
                for k in ["ratingValue", "reviewCount", "bestRating"] {
                    if let Some(val) = jget(rating, k) {
                        match val {
                            JVal::Num(n) => rf.push((k.to_string(), JVal::Num(n.clone()))),
                            JVal::Str(s) => rf.push((k.to_string(), JVal::Str(s.clone()))),
                            _ => {}
                        }
                    }
                }
                if !rf.is_empty() {
                    fields.push(("aggregateRating".to_string(), JVal::Obj(rf)));
                }
            }
        }
        "Event" => {
            for k in ["name", "startDate", "endDate", "description", "url"] {
                if let Some(val) = jget(v, k) {
                    jpush_str(&mut fields, k, val);
                }
            }
            if let Some(loc) = jget(v, "location") {
                if let Some(a) = jaddr(loc) {
                    fields.push(("location".to_string(), JVal::Str(a)));
                }
            }
            if let Some(org) = jget(v, "organizer") {
                jpush_name(&mut fields, "organizer", org);
            }
            if let Some(off) = jget(v, "offers") {
                if let Some(p) = jget(off, "price") {
                    match p {
                        JVal::Num(n) => fields.push(("price".to_string(), JVal::Num(n.clone()))),
                        JVal::Str(s) => fields.push(("price".to_string(), JVal::Str(s.clone()))),
                        _ => {}
                    }
                }
            }
        }
        "BreadcrumbList" => {
            let mut items: Vec<JVal> = Vec::new();
            if let Some(JVal::Arr(list)) = jget(v, "itemListElement") {
                for it in list {
                    let mut rec: Vec<(String, JVal)> = Vec::new();
                    let item = jget(it, "item");
                    let name = jget(it, "name")
                        .and_then(jstr)
                        .map(|s| s.to_string())
                        .or_else(|| item.and_then(jname));
                    if let Some(n) = name {
                        rec.push(("name".to_string(), JVal::Str(n)));
                    }
                    let url = item
                        .and_then(jstr)
                        .or_else(|| jget(it, "item").and_then(|x| jget(x, "url")).and_then(jstr));
                    if let Some(u) = url {
                        rec.push(("url".to_string(), JVal::Str(u.to_string())));
                    }
                    if !rec.is_empty() {
                        items.push(JVal::Obj(rec));
                    }
                }
            }
            if !items.is_empty() {
                fields.push(("items".to_string(), JVal::Arr(items)));
            }
        }
        _ => {}
    }
    jgeneric(v, &mut fields);
    if fields.len() < 2 {
        None
    } else {
        Some(JVal::Obj(fields))
    }
}

fn structured_from_jsonld(v: &JVal, out: &mut Vec<JVal>) {
    if out.len() >= 20 {
        return;
    }
    match v {
        JVal::Arr(a) => {
            for x in a {
                structured_from_jsonld(x, out);
            }
        }
        JVal::Obj(_) => {
            if let Some(JVal::Arr(g)) = jget(v, "@graph") {
                for x in g {
                    structured_from_jsonld(x, out);
                }
            }
            if let Some(rec) = structured_record(v) {
                out.push(rec);
            }
        }
        _ => {}
    }
}

/// All JSON-LD entities on the page, normalized to typed records and
/// serialized as one compact JSON array ("" when the page has none).
pub fn extract_structured(doc: &Document) -> String {
    let mut records: Vec<JVal> = Vec::new();
    for id in 0..doc.nodes.len() {
        if &*doc.nodes[id].tag != "script" {
            continue;
        }
        let ty = doc.attr(id, "type").unwrap_or("");
        if !ty.to_ascii_lowercase().contains("ld+json") {
            continue;
        }
        let t = doc.subtree_text(id, 8);
        if let Some(v) = parse_json(&t) {
            structured_from_jsonld(&v, &mut records);
        }
        if records.len() >= 20 {
            break;
        }
    }
    if records.is_empty() {
        return String::new();
    }
    let mut out = String::from("[");
    for (k, r) in records.iter().enumerate() {
        if k > 0 {
            out.push(',');
        }
        jval_write(r, &mut out);
    }
    out.push(']');
    out
}

/// Mine text from embedded app state: <noscript> fallbacks and JSON blobs
/// in <script> (ld+json articleBody, __NEXT_DATA__, Next.js flight payloads,
/// window.__INITIAL_STATE__,
/// framework hydration payloads). This rescues SSR/hydrated "JS shells"
/// whose visible DOM is nearly empty — the majority of JS-rendered pages an
/// agent meets — without executing any JavaScript.
fn extract_embedded(
    doc: &Document,
    final_url: &str,
    title: &str,
    description: &str,
) -> Option<Page> {
    let mut paras: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut total = 0usize;
    let mut urls: Vec<String> = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    for id in 0..doc.nodes.len() {
        let tag = &*doc.nodes[id].tag;
        if tag == "noscript" {
            let t = collapse_ws(&doc.subtree_text(id, 24));
            add_embedded_para(&t, &mut paras, &mut seen, &mut total);
        } else if tag == "script" {
            let t = doc.subtree_text(id, 4);
            if t.is_empty() {
                continue;
            }
            let is_flight = t.contains("__next_f.push");
            let raw_values: Vec<String> = if is_flight {
                Vec::new()
            } else {
                json_string_values(&t)
            };
            for v in raw_values {
                if looks_like_prose(&v) {
                    add_embedded_para(&v, &mut paras, &mut seen, &mut total);
                } else if (v.starts_with("http://") || v.starts_with("https://"))
                    && v.chars().count() < 300
                    && seen_urls.insert(v.clone())
                {
                    urls.push(v);
                    if urls.len() >= 40 {
                        break;
                    }
                }
            }
            if is_flight {
                for v in flight_strings(&t) {
                    if prose_enough(&v, 40) {
                        add_embedded_para(&v, &mut paras, &mut seen, &mut total);
                    }
                }
            }
        }
        if paras.len() >= 40 || total > 80_000 {
            break;
        }
    }
    if paras.is_empty() {
        return None;
    }
    let mut md = String::new();
    if !title.trim().is_empty() {
        md.push_str(&format!("# {}\n\n", collapse_ws(title).trim()));
    }
    md.push_str(&paras.join("\n\n"));
    let links: Vec<LinkRef> = urls
        .into_iter()
        .enumerate()
        .map(|(i, u)| LinkRef {
            id: format!("L{}", i + 1),
            text: truncate_chars(&u, 80),
            url: resolve_url(final_url, &u),
        })
        .collect();
    Some(Page {
        title: title.to_string(),
        description: description.to_string(),
        plain: String::new(),
        markdown: md,
        outline: Vec::new(),
        links,
        controls: Vec::new(),
        main_tag: "embedded-data".into(),
        dropped_dup_lines: 0,
        tables: 0,
        structured: String::new(),
        tables_data: Vec::new(),
    })
}

/// The chosen main subtree plus adjacent *prose* siblings (paragraphs,
/// headings, lists, quotes) under the same parent. Fixes a real blind
/// spot: a strong <article> main used to silently drop a trailing or
/// leading "<p><a>More information...</a></p>" (the classic example.com
/// shape) because it sits outside the chosen subtree. Container/chrome
/// siblings (div/nav/footer/...) stop the expansion.
fn expand_main_roots(doc: &Document, main_id: usize, body: usize) -> Vec<usize> {
    if main_id == body {
        return vec![main_id];
    }
    let mut parent: Vec<usize> = vec![usize::MAX; doc.nodes.len()];
    for (id, node) in doc.nodes.iter().enumerate() {
        for &c in &node.children {
            parent[c] = id;
        }
    }
    let par = parent[main_id];
    if par == usize::MAX {
        return vec![main_id];
    }
    let sibs = &doc.nodes[par].children;
    let pos = match sibs.iter().position(|&c| c == main_id) {
        Some(i) => i,
        None => return vec![main_id],
    };
    // 0 = formatting whitespace (step over), 1 = prose sibling (include),
    // 2 = anything else (stop the expansion on this side).
    let prose_kind = |id: usize| -> u8 {
        let node = &doc.nodes[id];
        let tag = &*node.tag;
        if tag == "#text" {
            if node.text.trim().is_empty() {
                0
            } else {
                1
            }
        } else if matches!(
            tag,
            "p" | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "ul"
                | "ol"
                | "blockquote"
                | "pre"
                | "dl"
                | "figure"
                | "table"
        ) {
            1
        } else {
            2
        }
    };
    let mut roots: Vec<usize> = Vec::new();
    let mut before: Vec<usize> = Vec::new();
    let mut i = pos;
    while i > 0 {
        i -= 1;
        match prose_kind(sibs[i]) {
            0 => continue,
            1 => before.push(sibs[i]),
            _ => break,
        }
    }
    before.reverse();
    roots.extend(before);
    roots.push(main_id);
    let mut j = pos + 1;
    while j < sibs.len() {
        match prose_kind(sibs[j]) {
            0 => j += 1,
            1 => {
                roots.push(sibs[j]);
                j += 1;
            }
            _ => break,
        }
    }
    roots
}

pub fn extract(doc: &Document, final_url: &str, opts: &ExtractOpts) -> Page {
    let base = match &doc.base_href {
        Some(b) => resolve_url(final_url, b),
        None => final_url.to_string(),
    };
    let body = doc.find_first("body").unwrap_or(0);
    let stats = compute_stats(doc);
    let style_rules = collect_style_rules(doc);
    // Parent map (Document stores children only): needed for CSS
    // descendant-selector matching in style_rule_hidden.
    let mut parents = vec![usize::MAX; doc.nodes.len()];
    for (id, node) in doc.nodes.iter().enumerate() {
        for &c in &node.children {
            parents[c] = id;
        }
    }
    let (main_id, main_desc) = choose_main(doc, &stats, body, opts.full, &style_rules, &parents);

    let mut r = Renderer {
        doc,
        base: base.clone(),
        opts,
        stats: &stats,
        links: Vec::new(),
        link_ids: HashMap::new(),
        outline: Vec::new(),
        tables: 0,
        tables_data: Vec::new(),
        style_rules,
        parents,
    };
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for root in expand_main_roots(doc, main_id, body) {
        r.render(root, &mut lines, &mut cur, 0);
    }
    Renderer::flush(&mut cur, &mut lines);

    // drop boilerplate repeated lines (keep first two occurrences)
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut seen_in_fence = false;
    let mut kept: Vec<String> = Vec::with_capacity(lines.len());
    let mut dropped = 0usize;
    for line in lines {
        if line.starts_with("```") {
            seen_in_fence = !seen_in_fence;
            kept.push(line);
            continue;
        }
        let dedupeable = !seen_in_fence
            && !line.starts_with('#')
            && !line.contains('|')
            && line.trim().len() >= 8;
        if dedupeable {
            let e = counts.entry(line.clone()).or_insert(0);
            *e += 1;
            if *e > 2 {
                dropped += 1;
                continue;
            }
        }
        kept.push(line);
    }
    let markdown = kept.join("\n");

    let mut title = doc.title.clone();
    if title.is_empty() {
        if let Some(h) = r.outline.first() {
            title = h.text.clone();
        }
    }
    let controls = collect_controls(doc, final_url, &base);
    let page = Page {
        title,
        description: doc.meta_description.clone(),
        markdown,
        plain: String::new(), // lazy: computed at render (--text only)
        outline: r.outline,
        links: r.links,
        controls,
        main_tag: main_desc,
        dropped_dup_lines: dropped,
        tables: r.tables,
        structured: extract_structured(doc),
        tables_data: r.tables_data.clone(),
    };
    // JS-shell fallback: visible text is thin but the page embeds its data
    // (SSR/hydration JSON, ld+json, <noscript>) — mine it instead of
    // returning a near-empty page. Never fires on substantive pages.
    if est_tokens(&page.markdown) < 60 {
        if let Some(ep) = extract_embedded(doc, final_url, &page.title, &page.description) {
            if est_tokens(&ep.markdown) > est_tokens(&page.markdown) {
                return ep;
            }
        }
    }
    page
}

pub fn strip_markdown(md: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in md.lines() {
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            out.push(line.to_string());
            continue;
        }
        let mut s = line.trim_start().to_string();
        if s == "---" {
            continue;
        }
        if s.starts_with('|') && s.contains("---") {
            continue;
        }
        while s.starts_with('#') {
            s.remove(0);
        }
        s = s.trim_start().to_string();
        if let Some(rest) = s.strip_prefix("> ") {
            s = rest.to_string();
        }
        if let Some(rest) = s.strip_prefix("- ") {
            s = rest.to_string();
        }
        // ordered list markers "12. "
        let digits: usize = s.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 && s[digits..].starts_with(". ") {
            s = s[digits + 2..].to_string();
        }
        if s.starts_with('|') {
            s = s
                .trim_matches(|c| c == '|' || c == ' ')
                .replace(" | ", "  ");
        }
        s = remove_link_refs(&s).replace('`', "");
        let s = s.trim_end().to_string();
        if s.is_empty() {
            if out.last().map(|l: &String| !l.is_empty()).unwrap_or(false) {
                out.push(String::new());
            }
            continue;
        }
        out.push(s);
    }
    while out.last().map(|l| l.is_empty()).unwrap_or(false) {
        out.pop();
    }
    out.join("\n")
}

fn remove_link_refs(s: &str) -> String {
    // remove " [L12]" sequences (ASCII pattern; byte scan is UTF-8 safe
    // because every byte matched is < 0x80 and slices fall on ASCII boundaries)
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut start = 0usize;
    let mut i = 0usize;
    while i + 3 < b.len() {
        if b[i] == b' ' && b[i + 1] == b'[' && b[i + 2] == b'L' {
            let mut j = i + 3;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 3 && j < b.len() && b[j] == b']' {
                out.push_str(&s[start..i]);
                start = j + 1;
                i = start;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&s[start..]);
    out
}

// ---------------------------------------------------------------- chunking / diff / find

/// Split markdown into chunks of at most ~max_tokens tokens, breaking at
/// heading/paragraph boundaries (sentences/chars only for huge paragraphs).
pub fn chunk_markdown(md: &str, max_tokens: usize) -> Vec<String> {
    let budget = if max_tokens == 0 { 1000 } else { max_tokens };
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_tokens = 0usize;
    let flush = |cur: &mut String, cur_tokens: &mut usize, chunks: &mut Vec<String>| {
        let t = cur.trim();
        if !t.is_empty() {
            chunks.push(t.to_string());
        }
        cur.clear();
        *cur_tokens = 0;
    };
    for line in md.lines() {
        let lt = est_tokens(line) + 1;
        let is_heading = line.starts_with('#');
        if is_heading && !cur.trim().is_empty() {
            flush(&mut cur, &mut cur_tokens, &mut chunks);
        }
        if lt > budget {
            flush(&mut cur, &mut cur_tokens, &mut chunks);
            // split very long line by sentences, then by chars if needed
            let pieces = split_long_line(line, budget);
            for (idx, p) in pieces.iter().enumerate() {
                if idx + 1 == pieces.len() {
                    cur.push_str(p);
                    cur_tokens = est_tokens(p);
                } else {
                    chunks.push(p.clone());
                }
            }
            continue;
        }
        if cur_tokens + lt > budget && !cur.trim().is_empty() {
            flush(&mut cur, &mut cur_tokens, &mut chunks);
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(line);
        cur_tokens += lt;
    }
    flush(&mut cur, &mut cur_tokens, &mut chunks);
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

fn split_long_line(line: &str, budget_tokens: usize) -> Vec<String> {
    let max_chars = budget_tokens.saturating_mul(4).max(200);
    let mut pieces: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_chars = 0usize;
    for sent in line.split_inclusive(". ") {
        let sent_chars = sent.chars().count();
        if cur_chars + sent_chars > max_chars && !cur.is_empty() {
            pieces.push(cur.trim().to_string());
            cur.clear();
            cur_chars = 0;
        }
        // a single huge "sentence": hard-split by chars (count tracked, not rescanned)
        let mut rest = sent;
        let mut rest_chars = sent_chars;
        while rest_chars > max_chars {
            if !cur.is_empty() {
                pieces.push(cur.trim().to_string());
                cur.clear();
                cur_chars = 0;
            }
            let cut: String = rest.chars().take(max_chars).collect();
            pieces.push(cut);
            let cut_end = rest
                .char_indices()
                .nth(max_chars)
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            rest = &rest[cut_end..];
            rest_chars -= max_chars;
        }
        cur.push_str(rest);
        cur_chars += rest_chars;
    }
    if !cur.trim().is_empty() {
        pieces.push(cur.trim().to_string());
    }
    if pieces.is_empty() {
        pieces.push(line.to_string());
    }
    pieces
}

/// Count chunks without building them (mirrors `chunk_markdown` limits).
pub fn count_chunks(md: &str, max_tokens: usize) -> usize {
    let budget = if max_tokens == 0 { 1000 } else { max_tokens };
    let mut count = 0usize;
    let mut cur_nonempty = false;
    let mut cur_tokens = 0usize;
    for line in md.lines() {
        let lt = est_tokens(line) + 1;
        if line.starts_with('#') && cur_nonempty {
            count += 1;
            cur_nonempty = false;
            cur_tokens = 0;
        }
        if lt > budget {
            if cur_nonempty {
                count += 1;
            }
            let pieces = split_long_line(line, budget);
            let n = pieces.len();
            count += n.saturating_sub(1);
            cur_nonempty = pieces.last().map(|p| !p.trim().is_empty()).unwrap_or(false);
            cur_tokens = pieces.last().map(|p| est_tokens(p)).unwrap_or(0);
            continue;
        }
        if cur_tokens + lt > budget && cur_nonempty {
            count += 1;
            cur_nonempty = false;
            cur_tokens = 0;
        }
        if line.chars().any(|c| !c.is_whitespace()) {
            cur_nonempty = true;
        }
        cur_tokens += lt;
    }
    if cur_nonempty {
        count += 1;
    }
    count.max(1)
}

/// Unified-style line diff: common prefix/suffix trimmed, LCS on the middle
/// (falls back to delete-all/insert-all when the middle is enormous).
pub fn diff_texts(old: &str, new: &str) -> String {
    if old == new {
        return "no changes\n".to_string();
    }
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf]
    {
        suf += 1;
    }
    let a_mid = &a[pre..a.len() - suf];
    let b_mid = &b[pre..b.len() - suf];
    let mut out = String::new();
    out.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        pre + 1,
        a_mid.len(),
        pre + 1,
        b_mid.len()
    ));
    let product = a_mid.len().saturating_mul(b_mid.len());
    if product <= 2_000_000 && !a_mid.is_empty() && !b_mid.is_empty() {
        // LCS lengths
        let cols = b_mid.len() + 1;
        let mut dp = vec![0u32; (a_mid.len() + 1) * cols];
        let at = |dp: &Vec<u32>, i: usize, j: usize| dp[i * cols + j];
        for i in (0..a_mid.len()).rev() {
            for j in (0..b_mid.len()).rev() {
                dp[i * cols + j] = if a_mid[i] == b_mid[j] {
                    at(&dp, i + 1, j + 1) + 1
                } else {
                    at(&dp, i + 1, j).max(at(&dp, i, j + 1))
                };
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < a_mid.len() && j < b_mid.len() {
            if a_mid[i] == b_mid[j] {
                out.push_str(&format!(" {}\n", a_mid[i]));
                i += 1;
                j += 1;
            } else if at(&dp, i + 1, j) >= at(&dp, i, j + 1) {
                out.push_str(&format!("-{}\n", a_mid[i]));
                i += 1;
            } else {
                out.push_str(&format!("+{}\n", b_mid[j]));
                j += 1;
            }
        }
        while i < a_mid.len() {
            out.push_str(&format!("-{}\n", a_mid[i]));
            i += 1;
        }
        while j < b_mid.len() {
            out.push_str(&format!("+{}\n", b_mid[j]));
            j += 1;
        }
    } else {
        for l in a_mid {
            out.push_str(&format!("-{}\n", l));
        }
        for l in b_mid {
            out.push_str(&format!("+{}\n", l));
        }
    }
    out.push_str(&format!(
        "({} unchanged context lines omitted)\n",
        pre + suf
    ));
    out
}

/// Extract the markdown section under a heading (exact heading-text match
/// first, then case-insensitive contains). Ends at the next heading of the
/// same or higher level. Returns None when no heading matches.
pub fn slice_section(md: &str, needle: &str) -> Option<String> {
    let lines: Vec<&str> = md.lines().collect();
    let heading_of = |line: &str| -> Option<(usize, String)> {
        let t = line.trim_start();
        let level = t.chars().take_while(|c| *c == '#').count();
        if level == 0 || !t[level..].starts_with(' ') && !t[level..].is_empty() {
            return None;
        }
        let text = t[level..].trim().trim_end_matches('#').trim().to_string();
        Some((level, text))
    };
    let mut start: Option<(usize, usize)> = None; // (line idx, level)
    for pass in 0..2 {
        for (i, line) in lines.iter().enumerate() {
            if let Some((level, text)) = heading_of(line) {
                let hit = if pass == 0 {
                    text.eq_ignore_ascii_case(needle.trim())
                } else {
                    contains_ci_ascii(&text, &needle.trim().to_ascii_lowercase())
                };
                if hit {
                    start = Some((i, level));
                    break;
                }
            }
        }
        if start.is_some() {
            break;
        }
    }
    let (s, lvl) = start?;
    let mut e = lines.len();
    for (i, line) in lines.iter().enumerate().skip(s + 1) {
        if let Some((l2, _)) = heading_of(line) {
            if l2 <= lvl {
                e = i;
                break;
            }
        }
    }
    Some(lines[s..e].join("\n"))
}

/// Only the table lines of a markdown document (fenced code excluded).
pub fn table_lines(md: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut in_fence = false;
    for line in md.lines() {
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence && line.starts_with('|') {
            out.push(line);
        }
    }
    out.join("\n")
}

/// Find excerpts around query matches. Returns (text, total_match_count).
fn emit_excerpt_blocks(lines: &[&str], matches: &[(usize, bool)], cap: usize) -> String {
    let mut out = String::new();
    let mut emitted: HashSet<usize> = HashSet::new();
    let mut shown = 0usize;
    for &(i, is_match) in matches {
        if shown >= cap {
            break;
        }
        let start = i.saturating_sub(1);
        let end = (i + 2).min(lines.len());
        let fresh: Vec<usize> = (start..end).filter(|k| !emitted.contains(k)).collect();
        if fresh.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n---\n");
        }
        for k in fresh {
            emitted.insert(k);
            let mark = if k == i && is_match { ">>" } else { "  " };
            out.push_str(&format!("{} {}: {}\n", mark, k + 1, lines[k]));
        }
        shown += 1;
    }
    out
}

/// Porter-lite stemming for query matching: enough to equate
/// borrowing/borrowed/borrows, running/run, studies/study. Applied to
/// both query terms and page words, so consistency matters more than
/// linguistic perfection.
fn stem_word(w: &str) -> String {
    let mut s: String = w
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if let Some(x) = s.strip_suffix("'s") {
        s = x.to_string();
    }
    fn dedouble(x: &str) -> String {
        let b: Vec<char> = x.chars().collect();
        let n = b.len();
        if n >= 3 && b[n - 1] == b[n - 2] && !"aeiou".contains(b[n - 1]) {
            b[..n - 1].iter().collect()
        } else {
            x.to_string()
        }
    }
    if s.len() > 4 && s.ends_with("ies") {
        s.truncate(s.len() - 3);
        s.push('y');
    } else if s.len() > 5 && s.ends_with("ing") {
        s.truncate(s.len() - 3);
        s = dedouble(&s);
    } else if s.len() > 4 && s.ends_with("ed") {
        s.truncate(s.len() - 2);
        s = dedouble(&s);
    } else if s.len() > 4
        && (s.ends_with("ches")
            || s.ends_with("shes")
            || s.ends_with("sses")
            || s.ends_with("xes")
            || s.ends_with("zes"))
    {
        s.truncate(s.len() - 2);
    } else if s.len() > 3 && s.ends_with('s') && !s.ends_with("ss") {
        s.truncate(s.len() - 1);
    } else if s.len() > 5 && s.ends_with("ly") {
        s.truncate(s.len() - 2);
    }
    s
}

/// (distinct terms matched, total matching words) for one line, using
/// stemmed whole-word matching plus a substring fallback for terms of
/// 4+ chars (so query "owner" still hits "ownership", but "cat" does
/// not hit "category").
fn line_term_score(line: &str, terms: &[String]) -> (usize, usize) {
    let mut seen: Vec<bool> = vec![false; terms.len()];
    let mut occ = 0usize;
    for w in line.split(|c: char| !c.is_alphanumeric()) {
        if w.len() < 2 {
            continue;
        }
        let st = stem_word(w);
        if st.len() < 2 {
            continue;
        }
        let wl = w.to_ascii_lowercase();
        for (ti, tm) in terms.iter().enumerate() {
            if st == *tm || (tm.len() >= 4 && wl.contains(tm.as_str())) {
                seen[ti] = true;
                occ += 1;
            }
        }
    }
    (seen.iter().filter(|&&x| x).count(), occ)
}

/// In-page find. Exact-phrase matching first (the documented behavior);
/// when the phrase never occurs, queries fall back to stemmed term
/// matching: lines matching every term (then all-but-one), ranked by
/// distinct-term coverage, hit count, and a heading bonus, emitted
/// best-first with line numbers. Context lines are emitted once.
pub fn find_excerpts(text: &str, query: &str) -> (String, usize) {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return ("(empty query — nothing to find)".to_string(), 0);
    }
    let lines: Vec<&str> = text.lines().collect();
    let phrase: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| contains_ci_ascii(l, &q))
        .map(|(i, _)| i)
        .collect();
    if !phrase.is_empty() {
        let m: Vec<(usize, bool)> = phrase.iter().map(|&i| (i, true)).collect();
        return (emit_excerpt_blocks(&lines, &m, 30), phrase.len());
    }
    let mut terms: Vec<String> = Vec::new();
    for w in q.split_whitespace() {
        let st = stem_word(w);
        if st.len() >= 2 && !terms.contains(&st) {
            terms.push(st);
        }
    }
    if terms.is_empty() {
        return (String::new(), 0);
    }
    let scores: Vec<(usize, usize)> = lines.iter().map(|l| line_term_score(l, &terms)).collect();
    let full = terms.len();
    let mut cands: Vec<usize> = scores
        .iter()
        .enumerate()
        .filter(|(_, s)| s.0 >= full)
        .map(|(i, _)| i)
        .collect();
    if cands.is_empty() && full >= 2 {
        cands = scores
            .iter()
            .enumerate()
            .filter(|(_, s)| s.0 >= full - 1)
            .map(|(i, _)| i)
            .collect();
    }
    if cands.is_empty() {
        return (String::new(), 0);
    }
    let total = cands.len();
    // Rank best-first: distinct terms, then hits (heading matches count
    // extra), then document order. Emitted in that order — line numbers
    // in each block still pin the excerpt to its source position.
    cands.sort_by(|&a, &b| {
        let rank = |i: usize| {
            let (d, o) = scores[i];
            let bonus = if lines[i].trim_start().starts_with('#') {
                3
            } else {
                0
            };
            (d, o + bonus)
        };
        rank(b).cmp(&rank(a)).then(a.cmp(&b))
    });
    cands.truncate(30);
    let m: Vec<(usize, bool)> = cands.iter().map(|&i| (i, scores[i].0 >= full)).collect();
    (emit_excerpt_blocks(&lines, &m, 30), total)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chunks_small() {
        let md = "# A\npara one two three\n\n## B\npara four five six";
        let c = chunk_markdown(md, 5);
        assert!(c.len() >= 2);
        assert!(c.iter().all(|x| est_tokens(x) <= 12));
    }
    #[test]
    fn diff_basic() {
        let d = diff_texts("a\nb\nc", "a\nx\nc");
        assert!(d.contains("-b") && d.contains("+x"));
        assert_eq!(diff_texts("a", "a"), "no changes\n");
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::html;

    #[test]
    fn auto_close_and_stripping() {
        let doc = html::parse(
            "<html><head><title>T &amp; C</title><script>evil()</script></head><body>\
             <nav><a href='/menu'>Menu</a></nav><main><article>\
             <h1>Head</h1><ul><li>one<li>two<li>three</ul>\
             <p>first para<p>second para with <a href='/x'>a link</a> &copy; 2026\
             </article></main><footer>footer noise</footer></body></html>",
        );
        let page = extract(&doc, "https://ex.com/dir/", &ExtractOpts::default());
        assert_eq!(page.title, "T & C");
        assert!(
            page.markdown.contains("- one"),
            "markdown: {}",
            page.markdown
        );
        assert!(page.markdown.contains("- two"));
        assert!(page.markdown.contains("second para"));
        assert!(page.markdown.contains("[L1]"));
        assert!(!page.markdown.contains("footer noise"));
        assert!(!page.markdown.contains("evil"));
        assert_eq!(page.links.len(), 1);
        assert_eq!(page.links[0].url, "https://ex.com/x");
        assert!(strip_markdown(&page.markdown).contains("© 2026"));
    }

    #[test]
    fn form_controls_collected() {
        let doc = html::parse(
            "<body><form action='/go' method='post'><label for='e'>Email</label>\
             <input id='e' name='email' type='email'>\
             <select name='p'><option value='a'>A</option><option selected value='b'>B</option></select>\
             <input type='checkbox' name='ok' checked>\
             <button type='submit' name='via' value='1'>Go</button></form></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert_eq!(page.controls.len(), 4);
        assert_eq!(page.controls[0].label, "Email");
        assert_eq!(page.controls[1].value, "b");
        assert!(page.controls[2].checked);
        assert_eq!(page.controls[3].method, "post");
        assert_eq!(
            page.controls[0].action.as_deref(),
            Some("https://ex.com/go")
        );
    }

    #[test]
    fn hidden_control_and_form_index() {
        let doc = html::parse(
            "<body><form action='/a'><input type='hidden' name='tok' value='sekrit'><input name='q'></form>             <form action='/a'><input name='other'></form></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        // hidden input collected; distinct forms get distinct indexes even with same action
        assert_eq!(page.controls.len(), 3);
        assert_eq!(page.controls[0].kind, "hidden");
        assert_eq!(page.controls[0].value, "sekrit");
        assert_eq!(page.controls[0].form_index, Some(0));
        assert_eq!(page.controls[2].form_index, Some(1));
    }

    #[test]
    fn section_and_tables() {
        let md = "# Top\nintro\n\n## Bench\n| a | b |\n| --- | --- |\n| 1 | 2 |\n\n## Other\ntext";
        let s = slice_section(md, "bench").unwrap();
        assert!(s.starts_with("## Bench"));
        assert!(s.contains("| 1 | 2 |"));
        assert!(!s.contains("Other"));
        assert!(slice_section(md, "missing").is_none());
        let tbl = table_lines(md);
        assert!(tbl.contains("| a | b |"));
        assert!(!tbl.contains("intro"));
    }

    #[test]
    fn find_empty_query() {
        let (text, n) = find_excerpts("a\nb", "");
        assert_eq!(n, 0);
        assert!(text.contains("empty"));
    }

    #[test]
    fn colspan_repeats_cell() {
        let doc =
            html::parse("<body><table><tr><td colspan='2'>wide</td><td>x</td></tr></table></body>");
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("| wide | wide | x |"),
            "md: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_inline_opacity_zero_removed() {
        let doc = html::parse(
            "<body><main><p>visible text</p><p style='opacity:0'>secret hidden</p></main></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("visible text"),
            "md: {}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("secret hidden"),
            "opacity:0 must be removed: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_inline_opacity_partial_kept() {
        // opacity:0.5 is semi-transparent but still visible — must be kept.
        let doc =
            html::parse("<body><main><p style='opacity:0.5'>faded but visible</p></main></body>");
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("faded but visible"),
            "md: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_inline_font_size_zero_removed() {
        let doc = html::parse(
            "<body><main><p>normal</p><p style='font-size:0'>tiny secret</p></main></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(page.markdown.contains("normal"), "md: {}", page.markdown);
        assert!(
            !page.markdown.contains("tiny secret"),
            "font-size:0 must be removed: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_inline_offscreen_removed() {
        let doc = html::parse(
            "<body><main><p>visible</p><p style='position:absolute; left:-9999px'>offscreen secret</p></main></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(page.markdown.contains("visible"), "md: {}", page.markdown);
        assert!(
            !page.markdown.contains("offscreen secret"),
            "off-screen must be removed: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_inline_display_none_still_removed() {
        let doc = html::parse(
            "<body><main><p>visible</p><p style='display:none'>display none secret</p></main></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            !page.markdown.contains("display none secret"),
            "md: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_style_rule_class_removed() {
        let doc = html::parse(
            "<html><head><style>.secret { opacity:0 }</style></head><body><main>\
             <p>visible text</p><p class='secret'>style-hidden secret</p></main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("visible text"),
            "md: {}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("style-hidden secret"),
            "style rule must remove: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_style_rule_id_removed() {
        let doc = html::parse(
            "<html><head><style>#hideme { display:none }</style></head><body><main>\
             <p>visible</p><p id='hideme'>id hidden secret</p></main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            !page.markdown.contains("id hidden secret"),
            "md: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_style_rule_tag_removed() {
        let doc = html::parse(
            "<html><head><style>p.gone { font-size:0 }</style></head><body><main>\
             <p>visible</p><p class='gone'>tag hidden secret</p></main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            !page.markdown.contains("tag hidden secret"),
            "md: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_style_rule_partial_opacity_kept() {
        // A style rule with partial opacity must NOT hide the content.
        let doc = html::parse(
            "<html><head><style>.faded { opacity:0.4 }</style></head><body><main>\
             <p class='faded'>faded but visible</p></main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("faded but visible"),
            "md: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_style_rule_unmatched_selector_kept() {
        // A rule that does not match this node must not hide it.
        let doc = html::parse(
            "<html><head><style>.other { display:none }</style></head><body><main>\
             <p>visible text</p></main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("visible text"),
            "md: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_important_and_offscreen_variants() {
        // !important must not evade display:none detection (inline or rule).
        let doc = html::parse(
            "<html><head><style>.a { display:none !important }</style></head>\
             <body><main><p>visible text</p>\
             <p class='a'>important hidden secret</p>\
             <p style='visibility:hidden !important'>inline important secret</p>\
             </main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("visible text"),
            "md: {}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("important hidden secret"),
            "md: {}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("inline important secret"),
            "md: {}",
            page.markdown
        );

        // Bare off-screen left (no position gate) and translateY hide.
        let doc = html::parse(
            "<body><main><p>visible text</p>\
             <p style='left:-9999px'>offscreen left secret</p>\
             <p style='transform:translateY(-5000px)'>offscreen ty secret</p>\
             <p style='transform:translate(3px,-4000px)'>offscreen t2y secret</p>\
             </main></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            !page.markdown.contains("offscreen left secret"),
            "md: {}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("offscreen ty secret"),
            "md: {}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("offscreen t2y secret"),
            "md: {}",
            page.markdown
        );
    }

    #[test]
    fn hidden_clip_clip_path_transparent_and_positive_offscreen() {
        // clip/clip-path collapses, transparent colour, text-indent push,
        // and huge positive offsets all hide an element.
        let doc = html::parse(
            "<html><head><style>\
             .clip { clip: rect(0,0,0,0) }\
             .cpath { clip-path: inset(100%) }\
             .trans { color: transparent }\
             </style></head><body><main><p>visible text</p>\
             <p class='clip'>clip secret</p>\
             <p class='cpath'>clip-path secret</p>\
             <p class='trans'>transparent secret</p>\
             <p style='text-indent:-9999px'>text-indent secret</p>\
             <p style='left:20000px'>positive left secret</p>\
             <p style='transform:translateY(20000px)'>positive ty secret</p>\
             </main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        for banned in [
            "clip secret",
            "clip-path secret",
            "transparent secret",
            "text-indent secret",
            "positive left secret",
            "positive ty secret",
        ] {
            assert!(
                !page.markdown.contains(banned),
                "{} must be hidden; md: {}",
                banned,
                page.markdown
            );
        }
        assert!(page.markdown.contains("visible text"));
    }

    #[test]
    fn hidden_uppercase_tag_selector_and_quoted_brace() {
        // Tag selectors are case-insensitive (HTML), and a '}' inside a
        // quoted string must not terminate the declaration block early
        // (which would misparse the FOLLOWING hiding rule).
        let doc = html::parse(
            "<html><head><style>\
             DIV { display:none }\
             </style></head><body><main><p>visible text</p>\
             <div>uppercase tag secret</div>\
             </main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            !page.markdown.contains("uppercase tag secret"),
            "md: {}",
            page.markdown
        );

        let doc = html::parse(
            "<html><head><style>\
             .weird { content:\"}\" }\
             .gone { display:none }\
             </style></head><body><main><p>visible text</p>\
             <p class='gone'>after quoted brace secret</p>\
             <p class='weird'>quoted brace content kept</p>\
             </main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            !page.markdown.contains("after quoted brace secret"),
            "md: {}",
            page.markdown
        );
        assert!(page.markdown.contains("quoted brace content kept"));
    }

    #[test]
    fn style_rules_unclosed_comment_terminates() {
        // An unterminated /* comment ends the sheet (it must not hang, and
        // rules parsed before it still apply).
        let rules = parse_style_rules(".a { display:none } /* never closed .b { opacity:0 }");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].0, ".a");
        // A comment-only sheet parses to nothing, without looping.
        assert!(parse_style_rules("/* unterminated").is_empty());
        assert!(parse_style_rules("").is_empty());
    }

    #[test]
    fn hidden_descendant_and_attr_selectors() {
        // Descendant combinators and attribute selectors must match.
        let doc = html::parse(
            "<html><head><style>\
             div .gone { display:none }\
             p[data-hide] { opacity:0 }\
             span[data-x='1'] { visibility:hidden }\
             </style></head><body><main>\
             <p>visible text</p>\
             <div><p class='gone'>descendant secret</p></div>\
             <p data-hide>attr presence secret</p>\
             <p><span data-x='1'>attr equals secret</span></p>\
             </main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("visible text"),
            "md: {}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("descendant secret"),
            "md: {}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("attr presence secret"),
            "md: {}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("attr equals secret"),
            "md: {}",
            page.markdown
        );

        // A descendant selector whose ancestor does not exist must NOT hide.
        let doc = html::parse(
            "<html><head><style>section .gone { display:none }</style></head>\
             <body><main><p>visible text</p><p class='gone'>not really hidden</p>\
             </main></body></html>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("not really hidden"),
            "unmatched ancestor must not hide: {}",
            page.markdown
        );
    }

    #[test]
    fn nested_only_list_item_keeps_children() {
        let doc = html::parse(
            "<body><article><ul><li><ul><li>deep item text</li></ul></li>\
             <li>outer item</li></ul></article></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("deep item text"),
            "md: {}",
            page.markdown
        );
        assert!(
            page.markdown.contains("outer item"),
            "md: {}",
            page.markdown
        );
    }

    #[test]
    fn definition_list_rendered_with_structure() {
        let doc = html::parse(
            "<body><article><dl>\
             <dt>Term One</dt><dd>Definition for term one.</dd>\
             <dt>Term Two</dt><dd>Definition for term two.</dd>\
             </dl></article></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        // Terms must be bolded and definitions indented — not concatenated
        // into a single inline blob (the old behavior for <dl>/<dt>/<dd>).
        assert!(
            page.markdown.contains("**Term One**"),
            "term not bolded: {}",
            page.markdown
        );
        assert!(
            page.markdown.contains("  Definition for term one."),
            "definition not indented: {}",
            page.markdown
        );
        assert!(page.markdown.contains("**Term Two**"));
        assert!(page.markdown.contains("  Definition for term two."));
    }

    #[test]
    fn ordered_list_type_markers() {
        // <ol type="a"> and <ol type="i"> must render lowercase/uppercase
        // letters and roman numerals, not always 1. 2. 3.
        let doc = html::parse(
            "<body><article>\
             <ol type='a'><li>alpha item</li><li>beta item</li></ol>\
             <ol type='A'><li>Upper alpha</li><li>Upper beta</li></ol>\
             <ol type='i'><li>first</li><li>second</li><li>third</li><li>fourth</li></ol>\
             <ol type='I'><li>Upper first</li></ol>\
             <ol><li>decimal one</li><li>decimal two</li></ol>\
             </article></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("a. alpha item"),
            "letter list: {}",
            page.markdown
        );
        assert!(
            page.markdown.contains("b. beta item"),
            "letter list: {}",
            page.markdown
        );
        assert!(
            page.markdown.contains("A. Upper alpha"),
            "uppercase letter list: {}",
            page.markdown
        );
        assert!(
            page.markdown.contains("i. first"),
            "roman list: {}",
            page.markdown
        );
        assert!(
            page.markdown.contains("iv. fourth"),
            "roman list: {}",
            page.markdown
        );
        assert!(
            page.markdown.contains("I. Upper first"),
            "uppercase roman list: {}",
            page.markdown
        );
        assert!(
            page.markdown.contains("1. decimal one"),
            "decimal list: {}",
            page.markdown
        );
    }

    #[test]
    fn adjacent_table_included_in_main_content() {
        // A table sitting next to the <article> (same parent) must be included
        // in main-content extraction, not silently dropped by the expansion
        // boundary.
        let doc = html::parse(
            "<body><div><article><p>Article body text here.</p></article>\
             <table><tr><th>H</th></tr><tr><td>V</td></tr></table></div></body>",
        );
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("| H |"),
            "table header missing: {}",
            page.markdown
        );
        assert!(
            page.markdown.contains("| V |"),
            "table cell missing: {}",
            page.markdown
        );
        assert!(page.markdown.contains("Article body text here."));
    }
}

#[cfg(test)]
mod tests2 {
    use super::*;

    #[test]
    fn feed_extraction() {
        let xml = "<rss><channel><title>Example Feed</title><item><title>First Post</title><link>https://ex.com/1</link><description>Summary one</description></item><item><title>Second</title><link>https://ex.com/2</link><description>Summary two</description></item></channel></rss>";
        assert!(looks_like_feed(xml));
        let doc = crate::html::parse(xml);
        let page = extract_feed(&doc, "https://ex.com/feed.xml");
        assert_eq!(page.title, "Example Feed");
        assert!(page.markdown.contains("First Post"), "md={}", page.markdown);
        assert!(
            page.markdown.contains("Summary two"),
            "md={}",
            page.markdown
        );
        assert_eq!(page.links.len(), 2);
        assert_eq!(page.links[0].url, "https://ex.com/1");
    }

    #[test]
    fn deep_nesting_flattens() {
        let xml = format!(
            "{}<p>deep text</p>{}",
            "<div>".repeat(2000),
            "</div>".repeat(2000)
        );
        let doc = crate::html::parse(&xml);
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(page.markdown.contains("deep text"), "md={}", page.markdown);
    }
}

#[cfg(test)]
mod tests3 {
    use super::*;

    #[test]
    fn embedded_ld_json_rescues_thin_shell() {
        let body = "This is a long article body paragraph with plenty of real words for extraction testing purposes today.";
        let html = format!("<html><head><title>Shell Page</title></head><body><div id=\"root\"></div><script type=\"application/ld+json\">{{\"@type\":\"Article\",\"headline\":\"Big Story\",\"articleBody\":\"{}\",\"author\":\"X\"}}</script></body></html>", body);
        let doc = crate::html::parse(&html);
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(page.markdown.contains(body), "md={}", page.markdown);
        assert_eq!(page.main_tag, "embedded-data");
    }

    #[test]
    fn embedded_next_data_rescues_thin_shell() {
        let html = r#"<html><head><title>App</title></head><body><div id="__next"></div><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"post":{"content":"React apps ship their initial state inline so the first paint has text before hydration runs at all here."}}}}</script></body></html>"#;
        let doc = crate::html::parse(html);
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("React apps ship"),
            "md={}",
            page.markdown
        );
        assert_eq!(page.main_tag, "embedded-data");
    }

    #[test]
    fn embedded_noscript_rescues_thin_shell() {
        let html = "<html><head><title>Shop</title></head><body><div id=\"app\"></div><noscript><p>Enable JavaScript to view this content properly. Our full catalogue of garden tools and seasonal offers is listed in the printed brochure available at every storefront counter.</p></noscript></body></html>";
        let doc = crate::html::parse(html);
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("full catalogue of garden tools"),
            "md={}",
            page.markdown
        );
    }

    #[test]
    fn form_enctype_captured() {
        let html = "<html><body><form enctype=\"multipart/form-data\" method=\"post\" action=\"/up\"><input type=\"file\" name=\"f\"><input type=\"text\" name=\"t\" value=\"v\"></form></body></html>";
        let doc = crate::html::parse(html);
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(!page.controls.is_empty(), "controls empty");
        assert_eq!(page.controls[0].enctype, "multipart/form-data");
    }
}

#[cfg(test)]
mod tests4 {
    use super::*;

    #[test]
    fn example_classic_keeps_trailing_link_para() {
        // Regression: the classic example.com shape must keep its final
        // link-only paragraph and the link itself.
        let html = "<!doctype html><html><head><title>Example Domain</title></head><body><div><h1>Example Domain</h1><p>This domain is for use in illustrative examples in documents. You may use it as:</p><ul><li>A domain name or URL</li><li>An email address</li><li>As a nameserver name</li></ul><p>No permission is required to use this domain in example code. Permitted uses:</p><ul><li>Domain names in documentation and code</li></ul><p><a href=\"https://www.iana.org/domains/example\">More information...</a></p></div></body></html>";
        let doc = crate::html::parse(html);
        let page = extract(&doc, "https://example.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("More information... [L1]"),
            "md={}",
            page.markdown
        );
        assert_eq!(page.links.len(), 1);
        assert_eq!(page.links[0].url, "https://www.iana.org/domains/example");
    }

    #[test]
    fn sibling_prose_around_article_kept_chrome_dropped() {
        let para = "Real article body text with enough words to win the main-content scoring round decisively here. ";
        let html = format!("<html>\n<head><title>T</title></head>\n<body>\n<p>Intro paragraph before the article that matters.</p>\n<article><h1>Head</h1>\n<p>{0}{0}{0}</p>\n<p>{0}{0}</p>\n</article>\n<p><a href=\"https://www.iana.org/domains/example\">More information...</a></p>\n<div class=\"sidebar\">SIDEBARNOISELINK <a href=\"https://sidebar.example/x\">side</a></div>\n</body></html>", para);
        let doc = crate::html::parse(&html);
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert!(
            page.markdown.contains("Intro paragraph before"),
            "md={}",
            page.markdown
        );
        assert!(
            page.markdown.contains("More information..."),
            "md={}",
            page.markdown
        );
        assert!(
            !page.markdown.contains("SIDEBARNOISELINK"),
            "md={}",
            page.markdown
        );
    }

    #[test]
    fn logo_image_link_filtered_from_link_table() {
        let long_alt = "A very long descriptive alt text for the site logo image that describes the branding in great detail here";
        let html = format!("<html><head><title>T</title></head><body><article><h1>Head</h1><p>Body text with a <a href=\"/wiki/File:Logo.svg\"><img alt=\"{}\">inline logo</a> and a <a href=\"/img/chart.png\"><img alt=\"Chart\">Chart image</a> plus <a href=\"https://ex.com/real\">real link</a>.</p></article></body></html>", long_alt);
        let doc = crate::html::parse(&html);
        let page = extract(&doc, "https://ex.com/wiki/", &ExtractOpts::default());
        for l in &page.links {
            assert!(
                !l.url.ends_with("Logo.svg"),
                "logo leaked into links: {:?}",
                l.url
            );
        }
        assert!(
            page.links.iter().any(|l| l.url.contains("chart.png")),
            "short-alt image link should stay: {:?}",
            page.links
        );
        assert!(
            page.links.iter().any(|l| l.url.contains("ex.com/real")),
            "real link missing"
        );
    }

    #[test]
    fn find_excerpts_phrase_then_term_and() {
        let text = "ownership of data matters here\nborrowing rules are strict indeed\nownership and borrowing both matter in this line\nfiller line without query terms today";
        let (out, n) = find_excerpts(text, "ownership borrowing");
        assert!(n >= 1, "n={} out={}", n, out);
        assert!(out.contains("ownership and borrowing"), "out={}", out);
        let (out2, n2) = find_excerpts(text, "borrowing rules");
        assert_eq!(n2, 1);
        assert!(out2.contains("borrowing rules are strict"), "out2={}", out2);
        let (_, n3) = find_excerpts(text, "nonexistentterm");
        assert_eq!(n3, 0);
    }

    #[test]
    fn find_excerpts_no_duplicate_context_lines() {
        let text = "alpha start line\nneedle one is here\nmiddle needle two\nomega end line";
        let (out, n) = find_excerpts(text, "needle");
        assert_eq!(n, 2);
        assert_eq!(out.matches("needle one is here").count(), 1, "out={}", out);
        assert_eq!(out.matches("middle needle two").count(), 1, "out={}", out);
    }
}

#[cfg(test)]
mod tests5 {
    use super::*;
    use crate::html;

    #[test]
    fn next_flight_payload_rescued() {
        let prose = "Teams of every size use this planning tool to turn scattered ideas into shipped software with clear ownership and momentum every single week.";
        let mut html = String::from("<html><head><title>App</title></head><body><div id=\"root\"></div><script>self.__next_f.push([1,\"1:{\\\"children\\\":\\\"");
        html.push_str(prose);
        html.push_str("\\\"}\"])</script></body></html>");
        let doc = html::parse(&html);
        let page = extract(&doc, "https://app.example/", &ExtractOpts::default());
        assert_eq!(
            page.main_tag, "embedded-data",
            "markdown: {}",
            page.markdown
        );
        assert!(page.markdown.contains(prose), "markdown: {}", page.markdown);
    }
}

#[cfg(test)]
mod tests6 {
    use super::*;

    #[test]
    fn unicode_escape_slicing_never_panics() {
        // \u followed by 3-byte chars: byte j+6 lands mid-char.
        // (Regression: this used to panic on &s[j+2..j+6].)
        let v = json_string_values("\"prefix \\u你好世界你好好 tail\"");
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("prefix"), "v={:?}", v);
        // invalid escape directly before a multibyte char
        let v2 = json_string_values("\"bad \\é😀 escape\"");
        assert_eq!(v2.len(), 1);
        // flight scanner shares the pattern
        let f = flight_strings(
            "self.__next_f.push([1,\"1:{\\\"t\\\":\\\"\\u你好世界你好 tail text here\\\"}\"])",
        );
        assert!(f.iter().any(|x| x.contains("tail text here")), "f={:?}", f);
    }
}

#[cfg(test)]
mod tests7 {
    use super::*;
    use crate::html;

    #[test]
    fn json_parser_basics() {
        let v = parse_json(r#"{"a":[1,2.5,"x\ny",true,null],"b":{"c":"é😀"}}"#).expect("parse");
        assert_eq!(
            jget(&v, "a").and_then(|x| match x {
                JVal::Arr(a) => a.get(2).and_then(jstr),
                _ => None,
            }),
            Some("x\ny")
        );
        assert_eq!(
            jget(&v, "b").and_then(|b| jget(b, "c")).and_then(jstr),
            Some("é😀")
        );
        let mut s = String::new();
        jval_write(&v, &mut s);
        assert!(s.contains("\"a\":[1,2.5,"), "roundtrip: {}", s);
        assert!(parse_json("{not json").is_none());
        assert!(parse_json("").is_none());
    }

    #[test]
    fn jsonld_structured_extraction() {
        let html = r#"<html><head><title>T</title>
<script type="application/ld+json">{"@context":"https://schema.org","@type":"FAQPage","mainEntity":[{"@type":"Question","name":"What is Rust?","acceptedAnswer":{"@type":"Answer","text":"A systems language."}},{"@type":"Question","name":"Is it fast?","acceptedAnswer":{"@type":"Answer","text":"Yes."}}]}</script>
<script type="application/ld+json">{"@type":"Article","headline":"Ferris News","author":{"@type":"Person","name":"Ada"},"datePublished":"2026-01-01"}</script>
<script type="application/ld+json">{"@type":"Product","name":"Widget","offers":{"@type":"Offer","price":9.99,"priceCurrency":"USD"},"aggregateRating":{"ratingValue":4.5,"reviewCount":12}}</script>
</head><body><p>body text</p></body></html>"#;
        let doc = html::parse(html);
        let sd = extract_structured(&doc);
        assert!(sd.starts_with('['), "sd={}", sd);
        assert!(sd.contains("\"type\":\"FAQPage\""), "sd={}", sd);
        assert!(sd.contains("\"q\":\"What is Rust?\""), "sd={}", sd);
        assert!(sd.contains("\"a\":\"A systems language.\""), "sd={}", sd);
        assert!(sd.contains("\"headline\":\"Ferris News\""), "sd={}", sd);
        assert!(sd.contains("\"author\":\"Ada\""), "sd={}", sd);
        assert!(sd.contains("\"type\":\"Product\""), "sd={}", sd);
        assert!(sd.contains("\"price\":9.99"), "sd={}", sd);
        assert!(sd.contains("\"ratingValue\":4.5"), "sd={}", sd);
        // no ld+json -> empty
        let doc2 = html::parse("<html><body><p>x</p></body></html>");
        assert_eq!(extract_structured(&doc2), "");
    }

    #[test]
    fn tables_data_captured() {
        let html = "<html><head><title>T</title></head><body><main><p>intro para text here</p><table><tr><th>Name</th><th>Age</th></tr><tr><td>Ada</td><td>36</td></tr><tr><td>Bo</td><td>7</td></tr></table></main></body></html>";
        let doc = html::parse(html);
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        assert_eq!(page.tables, 1);
        assert_eq!(page.tables_data.len(), 1);
        assert_eq!(
            page.tables_data[0][0],
            vec!["Name".to_string(), "Age".to_string()]
        );
        assert_eq!(
            page.tables_data[0][2],
            vec!["Bo".to_string(), "7".to_string()]
        );
    }
}

#[cfg(test)]
mod tests8 {
    use super::*;

    #[test]
    fn stem_equates_inflections() {
        assert_eq!(stem_word("borrowing"), "borrow");
        assert_eq!(stem_word("borrowed"), "borrow");
        assert_eq!(stem_word("running"), "run");
        assert_eq!(stem_word("studies"), "study");
        assert_eq!(stem_word("ownership"), "ownership");
        assert_eq!(stem_word("rules"), "rule");
        assert_eq!(stem_word("classes"), "class");
    }

    #[test]
    fn query_stems_single_and_multi() {
        // phrase "borrows" never occurs; stemming must ride to the rescue
        let text = "he borrowed the book.\nborrowing is fun.\nnothing here.";
        let (out, n) = find_excerpts(text, "borrows");
        assert_eq!(n, 2, "out={}", out);
        // multi-word: each line matches one stemmed term -> all-but-one tier
        let text2 = "she owns the borrowing rights\nborrowed books and owned pens";
        let (out2, n2) = find_excerpts(text2, "ownership borrowing");
        assert_eq!(n2, 2, "out={}", out2);
    }

    #[test]
    fn query_heading_boost_ranks_first() {
        let text = "borrowing mention one here\n# Borrowing Guide\nplain borrowing mention two";
        let (out, n) = find_excerpts(text, "borrows");
        assert_eq!(n, 3, "out={}", out);
        let hpos = out.find("Borrowing Guide").unwrap_or(usize::MAX);
        let ppos = out.find("plain borrowing").unwrap_or(usize::MAX);
        assert!(hpos < ppos, "heading not ranked first: {}", out);
    }
}

#[cfg(test)]
mod tests_deep {
    use super::*;
    #[test]
    fn rowspan_cells_carried() {
        let html = "<html><body><main><table><tr><th>A</th><th>B</th></tr><tr><td rowspan=\"2\">x</td><td>1</td></tr><tr><td>2</td></tr></table></main></body></html>";
        let doc = crate::html::parse(html);
        let page = extract(&doc, "https://ex.com/", &ExtractOpts::default());
        let expected: Vec<Vec<String>> = vec![
            vec!["A".to_string(), "B".to_string()],
            vec!["x".to_string(), "1".to_string()],
            vec!["x".to_string(), "2".to_string()],
        ];
        assert_eq!(page.tables_data, vec![expected]);
    }
    #[test]
    fn deep_json_rejected_not_crash() {
        let deep = format!("{}1{}", "[".repeat(5000), "]".repeat(5000));
        assert!(parse_json(&deep).is_none());
        let html = format!(
            "<html><head><script type=\"application/ld+json\">{{\"@type\":\"Article\",\"headline\":\"x\",\"w\":{}}}</script></head><body><p>b</p></body></html>",
            deep
        );
        let doc = crate::html::parse(&html);
        let _ = extract_structured(&doc); // must return, not abort
    }
}
