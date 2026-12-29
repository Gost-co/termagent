//! Web search for AI agents, written from scratch on top of TermAgent's own
//! HTML parser. No search-engine SDK, no API key, no new dependencies:
//! the query goes to DuckDuckGo's server-rendered HTML endpoints (never
//! cached), results are unwrapped from DDG redirect links, deduplicated,
//! ad-filtered, and emitted in the minimum-token wire format.

use crate::html::Document;
use crate::util::{collapse_ws, pct_decode, pct_encode};
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

pub fn search_url(query: &str, lite: bool) -> String {
    let host = if lite { "lite.duckduckgo.com/lite/" } else { "html.duckduckgo.com/html/" };
    format!("https://{}?q={}", host, pct_encode(query, true))
}

/// DuckDuckGo wraps outbound links:
/// `//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2F&rut=…`.
/// Unwrap to the real target, percent-decoded.
pub fn unwrap_redirect(href: &str) -> String {
    let h = href.trim();
    if let Some(pos) = h.find("uddg=") {
        let rest = &h[pos + 5..];
        let enc = rest.split('&').next().unwrap_or("");
        let decoded = pct_decode(enc);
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
    doc.attr(id, "class").map(|c| c.split_whitespace().any(|t| t == needle || t.contains(needle))).unwrap_or(false)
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
                    if class_contains(doc, nid, "result__snippet") || class_contains(doc, nid, "result-snippet") {
                        snippet = trunc(&node_text(doc, nid), 200);
                        break;
                    }
                    j += 1;
                }
                out.push(SearchResult { title, url, snippet });
            }
        }
        i += 1;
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
        assert_eq!(unwrap_redirect("https://example.com/x"), "https://example.com/x");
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
        assert_eq!(r.len(), 3, "results={:?}", r.iter().map(|x| &x.title).collect::<Vec<_>>());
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
        assert_eq!(search_url("rust lang", false), "https://html.duckduckgo.com/html/?q=rust+lang");
        assert!(search_url("a&b", true).contains("a%26b"));
    }
}
