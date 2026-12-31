//! Web search for AI agents, written from scratch on top of TermAgent's own
//! HTML parser. No search-engine SDK, no API key, no new dependencies:
//! the query goes to DuckDuckGo's server-rendered HTML endpoints (never
//! cached), results are unwrapped from DDG redirect links, deduplicated,
//! ad-filtered, and emitted in the minimum-token wire format.

use crate::html::Document;
use crate::util::{collapse_ws, pct_decode_strict, pct_encode};
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Engine {
    DdgHtml,
    DdgLite,
    Bing,
    Marginalia,
}

/// Short label for error reporting ("tried ddg-html (…), bing (…), …").
pub fn engine_name(engine: Engine) -> &'static str {
    match engine {
        Engine::DdgHtml => "ddg-html",
        Engine::DdgLite => "ddg-lite",
        Engine::Bing => "bing",
        Engine::Marginalia => "marginalia",
    }
}

pub fn search_url(query: &str, engine: Engine, page: usize) -> String {
    let q = pct_encode(query, true);
    let page = page.clamp(1, 10_000);
    match engine {
        Engine::DdgHtml => {
            let base = format!("https://html.duckduckgo.com/html/?q={}", q);
            if page > 1 {
                format!("{}&s={}", base, (page - 1).saturating_mul(10))
            } else {
                base
            }
        }
        Engine::DdgLite => {
            let base = format!("https://lite.duckduckgo.com/lite/?q={}", q);
            if page > 1 {
                format!("{}&s={}", base, (page - 1).saturating_mul(10))
            } else {
                base
            }
        }
        Engine::Bing => {
            let base = format!("https://www.bing.com/search?q={}", q);
            if page > 1 {
                format!("{}&first={}", base, 1 + (page - 1).saturating_mul(10))
            } else {
                base
            }
        }
        // Marginalia's pagination needs a session token (sst=…) minted by
        // a first-page response, so stateless --page>1 cannot page there;
        // serve page 1 (best-effort, like the other engines).
        Engine::Marginalia => format!("https://search.marginalia.nu/search?query={}", q),
    }
}

/// DuckDuckGo wraps outbound links:
/// `//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2F&rut=…`.
/// Unwrap to the real target, percent-decoded.
pub fn unwrap_redirect(href: &str) -> String {
    let h = href.trim();
    if let Some(pos) = h.find("uddg=") {
        let rest = &h[pos + 5..];
        let enc = rest.split('&').next().unwrap_or("");
        // Strict decode: the uddg value is a percent-encoded URL, not a
        // form component — a literal '+' in the target must survive.
        let decoded = pct_decode_strict(enc);
        if decoded.starts_with("http://") || decoded.starts_with("https://") {
            return decoded;
        }
    }
    if let Some(rest) = h.strip_prefix("//") {
        format!("https://{}", rest)
    } else {
        h.to_string()
    }
}

fn trunc(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let cut: String = s.chars().take(max_chars).collect();
    format!("{}…", cut.trim_end())
}

fn class_contains(doc: &Document, id: usize, needle: &str) -> bool {
    doc.attr(id, "class")
        .map(|c| {
            c.split_whitespace()
                .any(|t| t == needle || t.contains(needle))
        })
        .unwrap_or(false)
}

fn is_result_anchor(doc: &Document, id: usize, parent: &[usize]) -> bool {
    let node = &doc.nodes[id];
    if &*node.tag != "a" {
        return false;
    }
    if class_contains(doc, id, "result__snippet") || class_contains(doc, id, "result-snippet") {
        return false;
    }
    let href = doc.attr(id, "href").unwrap_or("");
    if href.is_empty() || href.contains("y.js") || href.contains("ad_domain") {
        return false; // sponsored/ad redirect
    }
    if class_contains(doc, id, "result__a") {
        return true; // html.duckduckgo.com result title link
    }
    // lite.duckduckgo.com: <td class="result-link"><a href="//duckduckgo.com/l/?uddg=…">
    // (Auxiliary icon/URL anchors also carry uddg hrefs, so the parent
    // class is what identifies a lite result — never the href alone.)
    let p = parent[id];
    p != usize::MAX && class_contains(doc, p, "result-link") && href.contains("uddg=")
}

fn node_text(doc: &Document, id: usize) -> String {
    collapse_ws(&doc.subtree_text(id, 12)).trim().to_string()
}

/// Parse one results page (html or lite markup) in document order.
/// Snippet = first `result__snippet`/`result-snippet` node after the anchor
/// and before the next result anchor.
pub fn parse_results(doc: &Document, max: usize) -> Vec<SearchResult> {
    // Preorder (document order) index list.
    let mut order: Vec<usize> = Vec::with_capacity(doc.nodes.len());
    let mut stack: Vec<usize> = vec![0];
    while let Some(id) = stack.pop() {
        order.push(id);
        for &c in doc.nodes[id].children.iter().rev() {
            stack.push(c);
        }
    }
    let mut parent: Vec<usize> = vec![usize::MAX; doc.nodes.len()];
    for (id, node) in doc.nodes.iter().enumerate() {
        for &c in &node.children {
            parent[c] = id;
        }
    }
    let mut out: Vec<SearchResult> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut i = 0usize;
    while i < order.len() && out.len() < max {
        let id = order[i];
        if is_result_anchor(doc, id, &parent) {
            let href = doc.attr(id, "href").unwrap_or("").to_string();
            let url = unwrap_redirect(&href);
            let title = trunc(&node_text(doc, id), 160);
            if url.starts_with("http") && !title.is_empty() && seen.insert(url.clone()) {
                let mut snippet = String::new();
                let mut j = i + 1;
                while j < order.len() {
                    let nid = order[j];
                    if is_result_anchor(doc, nid, &parent) {
                        break;
                    }
                    if class_contains(doc, nid, "result__snippet")
                        || class_contains(doc, nid, "result-snippet")
                    {
                        snippet = trunc(&node_text(doc, nid), 200);
                        break;
                    }
                    j += 1;
                }
                out.push(SearchResult {
                    title,
                    url,
                    snippet,
                });
            }
        }
        i += 1;
    }
    out
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'-' => Some(62),
            b'_' => Some(63),
            b'=' => Some(0),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i < bytes.len() {
        let chunk = &bytes[i..(i + 4).min(bytes.len())];
        let mut vals = [0u32; 4];
        for (k, &c) in chunk.iter().enumerate() {
            vals[k] = val(c)?;
        }
        let n = (vals[0] << 18) | (vals[1] << 12) | (vals[2] << 6) | vals[3];
        out.push((n >> 16) as u8);
        if chunk.len() > 2 && chunk[2] != b'=' {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 && chunk[3] != b'=' {
            out.push(n as u8);
        }
        i += 4;
    }
    Some(out)
}

/// Bing wraps targets as `https://www.bing.com/ck/a?...&u=a1<base64url>...`.
pub fn unwrap_bing(href: &str) -> Option<String> {
    let h = href.replace("&amp;", "&");
    if let Some(pos) = h.find("u=a1") {
        let rest = &h[pos + 4..];
        let enc = rest.split('&').next().unwrap_or("");
        if let Some(bytes) = b64url_decode(enc) {
            if let Ok(url) = String::from_utf8(bytes) {
                if url.starts_with("http://") || url.starts_with("https://") {
                    return Some(url);
                }
            }
        }
        return None;
    }
    if (href.starts_with("http://") || href.starts_with("https://"))
        && !href.contains("bing.com/ck/")
    {
        Some(href.to_string())
    } else {
        None
    }
}

/// True when some ancestor of `id` strictly between `id` and `stop`
/// (exclusive of both) is an <h2>. Used to pick the Bing result title
/// anchor over site-icon or auxiliary links inside the same li.b_algo.
fn in_h2_before(doc: &Document, parent: &[usize], mut id: usize, stop: usize) -> bool {
    loop {
        id = parent[id];
        if id == usize::MAX || id == stop {
            return false;
        }
        if &*doc.nodes[id].tag == "h2" {
            return true;
        }
    }
}

/// Parse Bing results: li.b_algo blocks, h2>a title link (ck/a redirect
/// unwrapped), div.b_caption / p.b_lineclamp* snippet.
pub fn parse_bing(doc: &Document, max: usize) -> Vec<SearchResult> {
    let mut parent: Vec<usize> = vec![usize::MAX; doc.nodes.len()];
    for (id, node) in doc.nodes.iter().enumerate() {
        for &c in &node.children {
            parent[c] = id;
        }
    }
    let mut order: Vec<usize> = Vec::with_capacity(doc.nodes.len());
    let mut stack: Vec<usize> = vec![0];
    while let Some(id) = stack.pop() {
        order.push(id);
        for &c in doc.nodes[id].children.iter().rev() {
            stack.push(c);
        }
    }
    let pos_in_order: std::collections::HashMap<usize, usize> =
        order.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    let mut out: Vec<SearchResult> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut idx = 0usize;
    while idx < order.len() && out.len() < max {
        let li = order[idx];
        idx += 1;
        if &*doc.nodes[li].tag != "li" || !class_contains(doc, li, "b_algo") {
            continue;
        }
        // block = from li until the next b_algo li
        let start = pos_in_order[&li];
        let mut end = order.len();
        for (j, &nid) in order.iter().enumerate().skip(start + 1) {
            if &*doc.nodes[nid].tag == "li" && class_contains(doc, nid, "b_algo") {
                end = j;
                break;
            }
        }
        let mut title = String::new();
        let mut url = String::new();
        let mut snippet = String::new();
        // Prefer the h2 title link. Modern Bing SERPs put a site-icon
        // anchor <a class="tilk"> earlier in the block; its subtree text
        // is the site name glued to a URL breadcrumb
        // ("rust-lang.org" + "https://doc.rust-lang.org › stable › book"),
        // which used to become the title because it was the first
        // unwrappable anchor. Candidates: h2 title anchors first, then
        // any other unwrappable anchor except the tilk icon link.
        let mut title_candidates: Vec<usize> = Vec::new();
        let mut other_candidates: Vec<usize> = Vec::new();
        for &nid in &order[start..end] {
            if &*doc.nodes[nid].tag != "a" {
                continue;
            }
            let href = doc.attr(nid, "href").unwrap_or("");
            if unwrap_bing(href).is_none() {
                continue;
            }
            if class_contains(doc, nid, "tilk") {
                continue; // site-icon anchor, not a title
            }
            if in_h2_before(doc, &parent, nid, li) {
                title_candidates.push(nid);
            } else {
                other_candidates.push(nid);
            }
        }
        title_candidates.extend(other_candidates);
        for nid in title_candidates {
            if let Some(href) = doc.attr(nid, "href") {
                if let Some(u) = unwrap_bing(href) {
                    url = u;
                    title = trunc(&node_text(doc, nid), 160);
                    break;
                }
            }
        }
        for &nid in &order[start..end] {
            if snippet.is_empty()
                && (class_contains(doc, nid, "b_caption")
                    || class_contains(doc, nid, "b_lineclamp"))
            {
                snippet = trunc(&node_text(doc, nid), 200);
            }
        }
        if !url.is_empty() && !title.is_empty() && seen.insert(url.clone()) {
            out.push(SearchResult {
                title,
                url,
                snippet,
            });
        }
    }
    out
}

fn inside_node(doc: &Document, parent: &[usize], mut id: usize, stop: usize) -> bool {
    let _ = doc;
    loop {
        if id == stop {
            return true;
        }
        if id == usize::MAX {
            return false;
        }
        id = parent[id];
    }
}

/// Parse Marginalia Search results (independent index, server-rendered).
/// Two layouts exist in the wild: the new UI (`h2.font-serif` title link,
/// `p.leading-relaxed` snippet; titles carry `<wbr>` soft-breaks) and the
/// old UI (`h2 > a.title`, `p.description`). Both are direct external
/// hrefs; a result heading is any `h2` whose title link qualifies.
pub fn parse_marginalia(doc: &Document, max: usize) -> Vec<SearchResult> {
    let mut parent: Vec<usize> = vec![usize::MAX; doc.nodes.len()];
    for (id, node) in doc.nodes.iter().enumerate() {
        for &c in &node.children {
            parent[c] = id;
        }
    }
    let mut order: Vec<usize> = Vec::with_capacity(doc.nodes.len());
    let mut stack: Vec<usize> = vec![0];
    while let Some(id) = stack.pop() {
        order.push(id);
        for &c in doc.nodes[id].children.iter().rev() {
            stack.push(c);
        }
    }
    let starts: Vec<usize> = order
        .iter()
        .enumerate()
        .filter(|(_, &id)| &*doc.nodes[id].tag == "h2")
        .map(|(i, _)| i)
        .collect();
    let mut out: Vec<SearchResult> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (k, &start) in starts.iter().enumerate() {
        if out.len() >= max {
            break;
        }
        let h2 = order[start];
        let end = starts.get(k + 1).copied().unwrap_or(order.len());
        let mut title = String::new();
        let mut url = String::new();
        let mut snippet = String::new();
        for &nid in &order[start..end] {
            let tag = &*doc.nodes[nid].tag;
            let title_anchor =
                class_contains(doc, h2, "font-serif") || class_contains(doc, nid, "title");
            if url.is_empty() && tag == "a" && title_anchor && inside_node(doc, &parent, nid, h2) {
                if let Some(href) = doc.attr(nid, "href") {
                    let href = href.replace("&amp;", "&");
                    if (href.starts_with("http://") || href.starts_with("https://"))
                        && !href.contains("marginalia.nu")
                        && !href.contains("web.archive.org")
                    {
                        url = href;
                        title = trunc(&node_text(doc, nid), 160);
                    }
                }
            }
            if snippet.is_empty()
                && (class_contains(doc, nid, "leading-relaxed")
                    || class_contains(doc, nid, "description"))
            {
                snippet = trunc(&node_text(doc, nid), 200);
            }
            if !url.is_empty() && !snippet.is_empty() {
                break;
            }
        }
        if !url.is_empty() && !title.is_empty() && seen.insert(url.clone()) {
            out.push(SearchResult {
                title,
                url,
                snippet,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwrap_ddg_redirects() {
        assert_eq!(
            unwrap_redirect("//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2Flearn&rut=abc"),
            "https://rust-lang.org/learn"
        );
        assert_eq!(
            unwrap_redirect("https://example.com/x"),
            "https://example.com/x"
        );
        assert_eq!(unwrap_redirect("//example.com/y"), "https://example.com/y");
    }

    #[test]
    fn parse_html_endpoint_fixture() {
        let html = r#"<div class="results">
          <div class="result"><h2><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fex.com%2Fone&rut=x">First Title</a></h2><a class="result__snippet">Snippet one</a></div>
          <div class="result"><h2><a class="result__a" href="https://ex.com/ad">Adlink</a></h2><a class="result__snippet">buy stuff</a></div>
          <div class="result"><h2><a class="result__a" href="//duckduckgo.com/y.js?ad_domain=ex.com">Sponsored</a></h2></div>
          <div class="result"><h2><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fex.com%2Fone&rut=y">Dup Title</a></h2><a class="result__snippet">dup</a></div>
          <div class="result"><h2><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fex.com%2Ftwo&rut=z">Second Title</a></h2><a class="result__snippet">Snippet two</a></div>
        </div>"#;
        let doc = crate::html::parse(html);
        let r = parse_results(&doc, 10);
        assert_eq!(
            r.len(),
            3,
            "results={:?}",
            r.iter().map(|x| &x.title).collect::<Vec<_>>()
        );
        assert_eq!(r[0].url, "https://ex.com/one");
        assert_eq!(r[0].snippet, "Snippet one");
        assert_eq!(r[2].title, "Second Title");
    }

    #[test]
    fn parse_lite_fixture() {
        let html = r#"<table><tr><td class="result-link"><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Flite.ex%2Fa&rut=q">Lite One</a></td></tr>
        <tr><td class="result-snippet">Lite snippet here</td></tr></table>"#;
        let doc = crate::html::parse(html);
        let r = parse_results(&doc, 10);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].url, "https://lite.ex/a");
        assert_eq!(r[0].snippet, "Lite snippet here");
    }

    #[test]
    fn search_url_encodes() {
        assert_eq!(
            search_url("rust lang", Engine::DdgHtml, 1),
            "https://html.duckduckgo.com/html/?q=rust+lang"
        );
        assert!(search_url("a&b", Engine::DdgLite, 1).contains("a%26b"));
        assert!(search_url("x", Engine::DdgHtml, 3).ends_with("&s=20"));
        assert!(search_url("x", Engine::Bing, 2).ends_with("&first=11"));
        assert_eq!(
            search_url("x", Engine::Bing, 1),
            "https://www.bing.com/search?q=x"
        );
        assert_eq!(
            search_url("rust lang", Engine::Marginalia, 1),
            "https://search.marginalia.nu/search?query=rust+lang"
        );
        assert_eq!(
            search_url("rust lang", Engine::Marginalia, 3),
            search_url("rust lang", Engine::Marginalia, 1)
        );
        assert!(search_url("x", Engine::DdgHtml, usize::MAX).ends_with("&s=99990"));
    }

    #[test]
    fn marginalia_parse_fixture() {
        let html = r#"<div class="bg-white rounded">
          <h2 class="text-md font-serif"><a href="https://ex.com/one">Day 5<wbr>4 — Rust <wbr>ownership</a></h2>
          <div class="text-sm mt-1"><a class="text-liteblue break-all" href="https://ex.com/one">https://ex.com/one</a></div>
          <p class="mt-2 leading-relaxed break-words">Ownership is Rust's central feature...</p>
          <a href="https://web.archive.org/web/*/https://ex.com/one">Wayback</a></div>
        <div class="bg-white rounded">
          <h2 class="text-md font-serif"><a href="https://ex.com/two">Second Result</a></h2>
          <p class="mt-2 leading-relaxed break-words">Second snippet text.</p></div>
        <h2 class="font-serif">Heading without a link</h2>"#;
        let doc = crate::html::parse(html);
        let r = parse_marginalia(&doc, 10);
        assert_eq!(
            r.len(),
            2,
            "results={:?}",
            r.iter().map(|x| &x.title).collect::<Vec<_>>()
        );
        assert_eq!(r[0].url, "https://ex.com/one");
        assert_eq!(r[0].title, "Day 54 — Rust ownership");
        assert!(
            r[0].snippet.contains("central feature"),
            "snip={}",
            r[0].snippet
        );
        assert_eq!(r[1].url, "https://ex.com/two");
        // old-UI layout: h2 > a.title + p.description
        let old_html = r#"<div class="card search-result"><h2><a tabindex="-1" class="title" rel="nofollow external" href="https://ex.com/old">Old Title</a></h2><p class="description">Old snippet here.</p></div>"#;
        let doc2 = crate::html::parse(old_html);
        let r2 = parse_marginalia(&doc2, 10);
        assert_eq!(r2.len(), 1, "old-ui results={:?}", r2);
        assert_eq!(r2[0].url, "https://ex.com/old");
        assert_eq!(r2[0].snippet, "Old snippet here.");
    }

    #[test]
    fn bing_unwrap_and_parse() {
        let enc = b64url_decode(
            "aHR0cHM6Ly9lbi53aWtpcGVkaWEub3JnL3dpa2kvUnVzdF8ocHJvZ3JhbW1pbmdfbGFuZ3VhZ2Up",
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(enc).unwrap(),
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        let html = format!(
            r#"<ol id="b_results"><li class="b_algo"><h2><a href="https://www.bing.com/ck/a?!&amp;p=x&amp;u=a1{}&amp;ntb=1">First Result</a></h2><div class="b_caption"><p class="b_lineclamp2">Snippet for the first result here.</p></div></li><li class="b_algo"><h2><a href="https://direct.example/two">Second Result</a></h2><p class="b_lineclamp1">Second snippet text.</p></li></ol>"#,
            "aHR0cHM6Ly9leGFtcGxlLmNvbS9vbmU"
        );
        let doc = crate::html::parse(&html);
        let r = parse_bing(&doc, 10);
        assert_eq!(r.len(), 2, "r={:?}", r);
        assert_eq!(r[0].url, "https://example.com/one");
        assert_eq!(r[0].title, "First Result");
        assert!(
            r[0].snippet.contains("Snippet for the first"),
            "snip={}",
            r[0].snippet
        );
        assert_eq!(r[1].url, "https://direct.example/two");
    }
}

#[cfg(test)]
mod tests_bing_tilk {
    use super::*;

    /// Regression: modern Bing SERPs place a site-icon anchor
    /// `<a class="tilk" aria-label="site">` (site name + URL breadcrumb
    /// as subtree text) before the real <h2> title link inside
    /// li.b_algo. parse_bing used to take the FIRST unwrappable anchor,
    /// yielding titles like "rust-lang.orghttps://doc.rust-lang.org › ...".
    #[test]
    fn bing_title_prefers_h2_over_tilk_icon_anchor() {
        // Minimal base64url of "https://doc.rust-lang.org/stable/book/"
        let u1 = "aHR0cHM6Ly9kb2MucnVzdC1sYW5nLm9yZy9zdGFibGUvYm9vay8";
        let html = format!(
            r#"<ol id="b_results"><li class="b_algo"><div class="b_tpcn"><a class="tilk" href="https://www.bing.com/ck/a?!&amp;u=a1{}&amp;ntb=1"><div class="tpic">rust-lang.org</div><div>https://doc.rust-lang.org &#8250; stable &#8250; book</div></a></div><h2><a href="https://www.bing.com/ck/a?!&amp;u=a1{}&amp;ntb=1">The <strong>Rust</strong> Programming Language</a></h2><div class="b_caption"><p class="b_lineclamp2">Snippet here.</p></div></li></ol>"#,
            u1, u1
        );
        let doc = crate::html::parse(&html);
        let r = parse_bing(&doc, 10);
        assert_eq!(r.len(), 1, "results={:?}", r.len());
        assert_eq!(r[0].title, "The Rust Programming Language");
        assert_eq!(r[0].url, "https://doc.rust-lang.org/stable/book/");
        assert!(
            !r[0].title.contains("https://"),
            "glued title: {}",
            r[0].title
        );
    }

    /// A block whose only anchor is the tilk icon link must not produce a
    /// result (no title), instead of a garbage title.
    #[test]
    fn bing_tilk_only_block_is_skipped() {
        let u1 = "aHR0cHM6Ly9leC5jb20vcGFnZQ";
        let html = format!(
            r#"<ol><li class="b_algo"><a class="tilk" href="https://www.bing.com/ck/a?!&amp;u=a1{}&amp;ntb=1">ex.com https://ex.com &#8250; page</a></li><li class="b_algo"><h2><a href="https://direct.example/ok">Good Title</a></h2><p class="b_lineclamp1">s</p></li></ol>"#,
            u1
        );
        let doc = crate::html::parse(&html);
        let r = parse_bing(&doc, 10);
        assert_eq!(
            r.len(),
            1,
            "results={:?}",
            r.iter().map(|x| &x.title).collect::<Vec<_>>()
        );
        assert_eq!(r[0].title, "Good Title");
    }
}
