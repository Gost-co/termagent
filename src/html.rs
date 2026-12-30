//! A small HTML tokenizer + tree builder written from scratch for this
//! project. Single pass over bytes, arena storage (Vec<Node>), no recursion
//! in the parser. It intentionally implements the subset of HTML error
//! recovery agents need: void elements, optional end tags (p/li/tr/td/...),
//! mis-nested/missing end tags, raw-text elements, comments, doctype.

use crate::util::decode_entities;
use std::collections::HashMap;
use std::rc::Rc;

/// Arena node. `tag` is interned (shared `Rc<str>`): a page may have a
/// million nodes but only ~150 distinct tag names, so interning removes a
/// heap allocation per node. `parent` was dropped — nothing read it, and
/// removing it shrinks every node by 8 bytes.
#[derive(Debug, Clone)]
pub struct Node {
    pub tag: Rc<str>, // lower-case tag name, "#root" or "#text"
    pub attrs: Vec<(String, String)>,
    pub children: Vec<usize>,
    pub text: String, // only for #text (and raw-text element payload holder)
}

impl Node {
    fn blank(tag: Rc<str>) -> Self {
        Node {
            tag,
            attrs: Vec::new(),
            children: Vec::new(),
            text: String::new(),
        }
    }
}

fn intern_tag(tags: &mut HashMap<String, Rc<str>>, name: &str) -> Rc<str> {
    if let Some(t) = tags.get(name) {
        return t.clone();
    }
    let t: Rc<str> = Rc::from(name);
    tags.insert(name.to_string(), t.clone());
    t
}

pub struct Document {
    pub nodes: Vec<Node>,
    pub title: String,
    pub base_href: Option<String>,
    pub meta_description: String,
}

impl Document {
    pub fn attr(&self, node: usize, name: &str) -> Option<&str> {
        self.nodes[node]
            .attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    pub fn has_attr(&self, node: usize, name: &str) -> bool {
        self.nodes[node].attrs.iter().any(|(k, _)| k == name)
    }
    pub fn find_first(&self, tag: &str) -> Option<usize> {
        self.nodes.iter().position(|n| &*n.tag == tag)
    }
    /// Concatenated descendant text (used for <title> and labels).
    pub fn subtree_text(&self, root: usize, max_depth: usize) -> String {
        let mut out = String::new();
        let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
        while let Some((id, depth)) = stack.pop() {
            let node = &self.nodes[id];
            if &*node.tag == "#text" {
                out.push_str(&node.text);
                continue;
            }
            if depth > max_depth {
                continue;
            }
            for &c in node.children.iter().rev() {
                stack.push((c, depth + 1));
            }
        }
        out
    }
}

pub fn is_void(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

pub fn is_raw_text(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "textarea"
            | "title"
            | "xmp"
            | "iframe"
            | "noembed"
            | "noframes"
            | "noscript"
    )
}

fn is_block_starter(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "details"
            | "div"
            | "dl"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "ul"
    )
}

/// Should an open element (`open`) be auto-closed when `new_tag` starts?
fn auto_closes(open: &str, new_tag: &str) -> bool {
    match open {
        "p" => is_block_starter(new_tag),
        "li" => new_tag == "li",
        "td" | "th" => matches!(new_tag, "td" | "th" | "tr"),
        "tr" => new_tag == "tr",
        "option" => matches!(new_tag, "option" | "optgroup"),
        "optgroup" => new_tag == "optgroup",
        "dt" | "dd" => matches!(new_tag, "dt" | "dd"),
        "head" => new_tag == "body",
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            matches!(new_tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
        }
        "button" => new_tag == "button",
        "a" => new_tag == "a",
        _ => false,
    }
}

const MAX_DEPTH: usize = 512;
const MAX_NODES: usize = 2_000_000;

/// Return the length of the comment close, relative to the bytes after
/// `<!--`. HTML treats `<!-->` and `<!--->` as abrupt empty comments, and
/// `--!>` as a parse-error comment close just like `-->`.
fn comment_close_len(after_open: &str) -> Option<usize> {
    if after_open.starts_with('>') {
        return Some(1);
    }
    if after_open.starts_with("->") {
        return Some(2);
    }
    let normal = after_open.find("-->").map(|p| p + 3);
    let bang = after_open.find("--!>").map(|p| p + 4);
    match (normal, bang) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

pub fn parse(html: &str) -> Document {
    // NUL bytes (binary garbage in pasted input) are not text; drop them
    // rather than emitting thousands of junk tokens downstream.
    let cleaned: std::borrow::Cow<str> = if html.contains('\0') {
        std::borrow::Cow::Owned(html.replace('\0', ""))
    } else {
        std::borrow::Cow::Borrowed(html)
    };
    let html = &*cleaned;
    let bytes = html.as_bytes();
    let n = bytes.len();
    let mut tags: HashMap<String, Rc<str>> = HashMap::new();
    let text_tag = intern_tag(&mut tags, "#text");
    let mut doc = Document {
        nodes: vec![Node::blank(Rc::from("#root"))],
        title: String::new(),
        base_href: None,
        meta_description: String::new(),
    };
    let mut stack: Vec<usize> = vec![0];
    let mut i = 0usize;

    let add_node = |doc: &mut Document, node: Node| -> usize {
        doc.nodes.push(node);
        doc.nodes.len() - 1
    };

    while i < n {
        if doc.nodes.len() >= MAX_NODES {
            break;
        }
        if bytes[i] == b'<' && i + 1 < n {
            let next = bytes[i + 1];
            // ---- comments, doctype, CDATA, processing instructions
            if next == b'!' {
                if html[i..].starts_with("<!--") {
                    match comment_close_len(&html[i + 4..]) {
                        Some(p) => i += 4 + p,
                        None => break,
                    }
                } else if html[i..].starts_with("<![CDATA[") {
                    match html[i + 9..].find("]]>") {
                        Some(p) => {
                            let text = html[i + 9..i + 9 + p].to_string();
                            let parent = *stack.last().unwrap();
                            let id = add_node(
                                &mut doc,
                                Node {
                                    tag: text_tag.clone(),
                                    attrs: Vec::new(),
                                    children: Vec::new(),
                                    text,
                                },
                            );
                            push_child(&mut doc, parent, id);
                            i += 9 + p + 3;
                        }
                        None => break,
                    }
                } else {
                    match find_byte(bytes, i, b'>') {
                        Some(p) => i = p + 1,
                        None => break,
                    }
                }
                continue;
            }
            if next == b'?' {
                match find_byte(bytes, i, b'>') {
                    Some(p) => i = p + 1,
                    None => break,
                }
                continue;
            }
            // ---- end tag
            if next == b'/' {
                let name_start = i + 2;
                let mut j = name_start;
                while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
                    j += 1;
                }
                let name_slice = &html[name_start..j];
                let name_owned: String;
                let name: &str = if name_slice.bytes().any(|b| b.is_ascii_uppercase()) {
                    name_owned = name_slice.to_ascii_lowercase();
                    &name_owned
                } else {
                    name_slice
                };
                match find_byte(bytes, j, b'>') {
                    Some(p) => i = p + 1,
                    None => i = n,
                }
                if !name.is_empty() && !is_void(name) {
                    close_tag(&mut stack, &doc, name);
                }
                continue;
            }
            // ---- start tag (must begin with a letter)
            if next.is_ascii_alphabetic() {
                let name_start = i + 1;
                let mut j = name_start;
                while j < n
                    && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-' || bytes[j] == b'_')
                {
                    j += 1;
                }
                let name_slice = &html[name_start..j];
                let name_owned: String;
                let name: &str = if name_slice.bytes().any(|b| b.is_ascii_uppercase()) {
                    name_owned = name_slice.to_ascii_lowercase();
                    &name_owned
                } else {
                    name_slice
                };
                let mut attrs: Vec<(String, String)> = Vec::new();
                let mut self_closing = false;
                // attribute scan
                while j < n {
                    while j < n && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j >= n {
                        break;
                    }
                    if bytes[j] == b'>' {
                        j += 1;
                        break;
                    }
                    if bytes[j] == b'/' {
                        if j + 1 < n && bytes[j + 1] == b'>' {
                            self_closing = true;
                            j += 2;
                            break;
                        }
                        j += 1;
                        continue;
                    }
                    let a_start = j;
                    while j < n
                        && !bytes[j].is_ascii_whitespace()
                        && bytes[j] != b'='
                        && bytes[j] != b'>'
                        && bytes[j] != b'/'
                    {
                        j += 1;
                    }
                    let a_name = html[a_start..j].to_ascii_lowercase();
                    while j < n && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    let mut a_val = String::new();
                    if j < n && bytes[j] == b'=' {
                        j += 1;
                        while j < n && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j < n && (bytes[j] == b'"' || bytes[j] == b'\'') {
                            let q = bytes[j];
                            j += 1;
                            let v_start = j;
                            while j < n && bytes[j] != q {
                                j += 1;
                            }
                            a_val = decode_entities(&html[v_start..j]);
                            if j < n {
                                j += 1; // closing quote
                            }
                        } else {
                            let v_start = j;
                            while j < n && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                                j += 1;
                            }
                            a_val = decode_entities(&html[v_start..j]);
                        }
                    }
                    if !a_name.is_empty() && !attrs.iter().any(|(k, _)| *k == a_name) {
                        attrs.push((a_name, a_val));
                    }
                }
                i = j;

                // auto-close optional-end-tag elements
                while stack.len() > 1 {
                    let should_close = auto_closes(&doc.nodes[*stack.last().unwrap()].tag, name);
                    if should_close {
                        stack.pop();
                    } else {
                        break;
                    }
                }
                let parent = *stack.last().unwrap();
                let mut node = Node::blank(intern_tag(&mut tags, name));
                node.attrs = attrs;
                let id = add_node(&mut doc, node);
                push_child(&mut doc, parent, id);

                // capture <title>, <base>, meta description
                match name {
                    "base" => {
                        if doc.base_href.is_none() {
                            if let Some(h) = doc.attr(id, "href") {
                                doc.base_href = Some(h.to_string());
                            }
                        }
                    }
                    "meta" => {
                        let nm = doc.attr(id, "name").unwrap_or("").to_ascii_lowercase();
                        let prop = doc.attr(id, "property").unwrap_or("").to_ascii_lowercase();
                        if (nm == "description" || prop == "og:description")
                            && doc.meta_description.is_empty()
                        {
                            if let Some(c) = doc.attr(id, "content") {
                                doc.meta_description = c.to_string();
                            }
                        }
                    }
                    _ => {}
                }

                if is_raw_text(name) && !self_closing {
                    // consume everything up to </name
                    let rest = &html[i..];
                    match find_raw_close(rest, name) {
                        Some(p) => {
                            let raw = &rest[..p];
                            let text = if name == "title" || name == "textarea" {
                                decode_entities(raw)
                            } else {
                                raw.to_string()
                            };
                            let tid = add_node(
                                &mut doc,
                                Node {
                                    tag: text_tag.clone(),
                                    attrs: Vec::new(),
                                    children: Vec::new(),
                                    text,
                                },
                            );
                            push_child(&mut doc, id, tid);
                            i += p;
                            // consume the end tag itself
                            match find_byte(bytes, i, b'>') {
                                Some(gt) => i = gt + 1,
                                None => i = n,
                            }
                        }
                        None => {
                            let text = rest.to_string();
                            let tid = add_node(
                                &mut doc,
                                Node {
                                    tag: text_tag.clone(),
                                    attrs: Vec::new(),
                                    children: Vec::new(),
                                    text,
                                },
                            );
                            push_child(&mut doc, id, tid);
                            i = n;
                        }
                    }
                    continue;
                }

                if !is_void(name) && !self_closing && stack.len() <= MAX_DEPTH {
                    stack.push(id);
                }
                continue;
            }
            // '<' followed by something else: literal text, fall through
        }

        // ---- text run up to next '<'
        let start = i;
        let mut j = i;
        if bytes[j] == b'<' {
            j += 1; // stray '<' is text; include it and continue to next '<'
        }
        while j < n && bytes[j] != b'<' {
            j += 1;
        }
        if j > start {
            let raw = &html[start..j];
            let text = decode_entities(raw);
            if !text.is_empty() {
                let parent = *stack.last().unwrap();
                let id = add_node(
                    &mut doc,
                    Node {
                        tag: text_tag.clone(),
                        attrs: Vec::new(),
                        children: Vec::new(),
                        text,
                    },
                );
                push_child(&mut doc, parent, id);
            }
        }
        i = j;
    }

    // An SVG <title> labels the graphic; it is not the HTML document's
    // title. Walk in document order and ignore titles below an <svg>
    // ancestor, while retaining the first ordinary HTML title.
    let mut title = None;
    let mut stack = vec![(0usize, false)];
    while let Some((id, inside_svg)) = stack.pop() {
        let node = &doc.nodes[id];
        let tag = &*node.tag;
        if tag == "title" && !inside_svg && title.is_none() {
            title = Some(id);
        }
        let child_inside_svg = inside_svg || tag == "svg";
        for &c in node.children.iter().rev() {
            stack.push((c, child_inside_svg));
        }
    }
    if let Some(t) = title {
        doc.title = crate::util::collapse_ws(&doc.subtree_text(t, 8));
    }
    doc
}

fn push_child(doc: &mut Document, parent: usize, child: usize) {
    doc.nodes[parent].children.push(child);
}

fn close_tag(stack: &mut Vec<usize>, doc: &Document, name: &str) {
    // find nearest matching open element; pop it and everything above
    for idx in (1..stack.len()).rev() {
        if &*doc.nodes[stack[idx]].tag == name {
            stack.truncate(idx);
            return;
        }
    }
}

/// Case-insensitive search for the *appropriate* end tag `</tag` in `hay`:
/// the character after the tag name must be whitespace, '/', '>' or EOF
/// (so `</scriptx>` does not close a <script>). Searches for "</" first
/// (std's substring search is memchr-accelerated) instead of scanning
/// every byte.
fn find_raw_close(hay: &str, tag_lower: &str) -> Option<usize> {
    let hb = hay.as_bytes();
    let tb = tag_lower.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = hay[from..].find("</") {
        let i = from + rel;
        let name_start = i + 2;
        let name_end = name_start + tb.len();
        if name_end <= hb.len() && hb[name_start..name_end].eq_ignore_ascii_case(tb) {
            let boundary_ok = name_end >= hb.len()
                || matches!(
                    hb[name_end],
                    b'\t' | b'\n' | 0x0c | b'\r' | b' ' | b'/' | b'>'
                );
            if boundary_ok {
                return Some(i);
            }
        }
        from = i + 2;
    }
    None
}

fn find_byte(bytes: &[u8], from: usize, b: u8) -> Option<usize> {
    (from..bytes.len()).find(|&k| bytes[k] == b)
}
