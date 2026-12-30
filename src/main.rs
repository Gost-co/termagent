mod codecs;
mod extract;
mod fetch;
mod html;
mod pdf;
mod search;
mod tui;
mod util;

use extract::{chunk_markdown, diff_texts, find_excerpts, ExtractOpts, Page};
use fetch::{default_cache_dir, FetchOpts, FetchResult, Request};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use util::{
    collapse_ws, decode_charset, est_tokens, fnv_hex, json_str, origin_of, pct_decode, pct_encode,
    truncate_to_tokens, window_start_for_tokens, strip_fragment,
};

const VERSION: &str = "1.11.0";
const SCHEMA: u32 = 1;

#[derive(Debug, Clone)]
struct FetchParams {
    url: String,
    format: String, // "" = auto, json | md | text | outline | links
    max_tokens: Option<usize>,
    chunk: Option<usize>, // 1-based
    chunk_size: usize,
    query: Option<String>,
    sections: Vec<String>,
    jar: Option<String>,
    filters: Vec<String>,
    tables_only: bool,
    compact: bool,
    min: bool,
    full_json: bool,
    no_links: bool,
    diff: bool,
    full: bool,
    links_only: bool,
    outline_only: bool,
    no_cache: bool,
    ignore_robots: bool,
    timeout: u64,
    max_bytes: usize,
    click: Option<String>,
    fills: Vec<(String, String)>,
    submit: Option<String>,
    inline_links: bool,
    include_images: bool,
    cache_dir: Option<PathBuf>,
    user_agent: Option<String>,
    base: Option<String>,
    depth: usize,
    max_pages: usize,
    any_host: bool,
    fail_on_http_error: bool,
    block_non_public: bool,
    serve_token: Option<String>,
    structured_only: bool,
    tables_json: bool,
}

impl Default for FetchParams {
    fn default() -> Self {
        FetchParams {
            url: String::new(),
            format: String::new(),
            max_tokens: None,
            chunk: None,
            chunk_size: 1000,
            query: None,
            sections: Vec::new(),
            jar: None,
            filters: Vec::new(),
            tables_only: false,
            compact: false,
            min: false,
            full_json: false,
            no_links: false,
            diff: false,
            full: false,
            links_only: false,
            outline_only: false,
            no_cache: false,
            ignore_robots: false,
            timeout: 20,
            max_bytes: 8 * 1024 * 1024,
            click: None,
            fills: Vec::new(),
            submit: None,
            inline_links: false,
            include_images: true,
            cache_dir: None,
            user_agent: None,
            base: None,
            depth: 1,
            max_pages: 20,
            any_host: false,
            fail_on_http_error: false,
            block_non_public: false,
            serve_token: None,
            structured_only: false,
            tables_json: false,
        }
    }
}

impl FetchParams {
    fn fetch_opts(&self) -> FetchOpts {
        FetchOpts {
            timeout_secs: self.timeout,
            user_agent: self.user_agent.clone().unwrap_or_else(|| format!("termagent/{} (AI-agent terminal browser; +https://github.com/Gost-co/termagent)", VERSION)),
            cache_dir: Some(self.cache_dir.clone().unwrap_or_else(default_cache_dir)),
            no_cache: self.no_cache,
            ignore_robots: self.ignore_robots,
            max_bytes: self.max_bytes,
            block_non_public: self.block_non_public,
            jar: self.jar.clone(),
        }
    }
    fn extract_opts(&self) -> ExtractOpts {
        ExtractOpts {
            full: self.full,
            inline_links: self.inline_links,
            include_images: self.include_images,
        }
    }
    fn resolved_format(&self) -> String {
        if !self.format.is_empty() {
            return self.format.clone();
        }
        if std::io::stdout().is_terminal() {
            "md".to_string()
        } else {
            "json".to_string()
        }
    }
}

fn main() {
    // Die quietly on SIGPIPE (like every Unix filter) instead of
    // panicking inside eprintln!/println! when a downstream pipe
    // closes early (`| head`, closed stderr under cron/supervisors).
    // With panic=abort that panic is a SIGABRT and a lost error path.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = match parse_cli() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}\n\n{}", e, SHORT_HELP);
            std::process::exit(2);
        }
    };
    let code = run(cli);
    std::process::exit(code);
}

struct Cli {
    cmd: String,
    positional: Vec<String>,
    params: FetchParams,
    port: u16,
    host: String,
    base: Option<String>,
    output: Option<String>,
    stdin: bool,
    clipboard: bool,
    search_max: usize,
    search_open: Option<usize>,
    source_top: usize,
    search_engine: String,
    search_page: usize,
    serve_token: Option<String>,
    serve_allow_private: bool,
}

fn parse_cli() -> Result<Cli, String> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut cli = Cli {
        cmd: String::new(),
        positional: Vec::new(),
        params: FetchParams::default(),
        port: 8787,
        host: "127.0.0.1".to_string(),
        base: None,
        output: None,
        stdin: false,
        clipboard: false,
        search_max: 10,
        search_open: None,
        source_top: 3,
        search_engine: String::new(),
        search_page: 1,
        serve_token: None,
        serve_allow_private: false,
    };
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].clone();
        let (flag, inline_val): (String, Option<String>) = if let Some((f, v)) = arg.split_once('=')
        {
            if f.starts_with("--") {
                (f.to_string(), Some(v.to_string()))
            } else {
                (arg.clone(), None)
            }
        } else {
            (arg.clone(), None)
        };
        let take_val =
            |i: &mut usize, inline: &Option<String>, name: &str| -> Result<String, String> {
                if let Some(v) = inline {
                    return Ok(v.clone());
                }
                if *i + 1 >= argv.len() {
                    return Err(format!("flag {} needs a value", name));
                }
                *i += 1;
                Ok(argv[*i].clone())
            };
        match flag.as_str() {
            "--json" => cli.params.format = "json".into(),
            "--md" => cli.params.format = "md".into(),
            "--text" => cli.params.format = "text".into(),
            "--full" => cli.params.full = true,
            "--links-only" => cli.params.links_only = true,
            "--outline-only" => cli.params.outline_only = true,
            "--no-cache" => cli.params.no_cache = true,
            "--ignore-robots" => cli.params.ignore_robots = true,
            "--diff" => cli.params.diff = true,
            "--inline-links" => cli.params.inline_links = true,
            "--no-inline-links" => cli.params.inline_links = false,
            "--no-images" => cli.params.include_images = false,
            "--any-host" => cli.params.any_host = true,
            "--fail" => cli.params.fail_on_http_error = true,
            "--stdin" => cli.stdin = true,
            "--clipboard" => cli.clipboard = true,
            "--help" | "-h" => {
                cli.cmd = "help".into();
            }
            "--version" | "-V" => {
                cli.cmd = "version".into();
            }
            "--format" => cli.params.format = take_val(&mut i, &inline_val, &flag)?,
            "--max-tokens" | "--budget" => {
                cli.params.max_tokens = Some(
                    take_val(&mut i, &inline_val, &flag)?
                        .parse()
                        .map_err(|_| "bad --max-tokens".to_string())?,
                )
            }
            "--chunk" => {
                cli.params.chunk = Some(
                    take_val(&mut i, &inline_val, &flag)?
                        .parse()
                        .map_err(|_| "bad --chunk".to_string())?,
                )
            }
            "--chunk-size" => {
                cli.params.chunk_size = take_val(&mut i, &inline_val, &flag)?
                    .parse()
                    .map_err(|_| "bad --chunk-size".to_string())?
            }
            "--query" | "-q" => cli.params.query = Some(take_val(&mut i, &inline_val, &flag)?),
            "--section" => {
                // Repeatable: --section A --section B (one fetch, local slices).
                let v = take_val(&mut i, &inline_val, &flag)?;
                cli.params.sections.push(v);
            }
            "--tables-only" => cli.params.tables_only = true,
            "--compact" => cli.params.compact = true,
            "--min" => cli.params.min = true,
            "--full-json" => cli.params.full_json = true,
            "--no-links" => cli.params.no_links = true,
            "--timeout" => {
                cli.params.timeout = take_val(&mut i, &inline_val, &flag)?
                    .parse()
                    .map_err(|_| "bad --timeout".to_string())?
            }
            "--max-bytes" => {
                cli.params.max_bytes = take_val(&mut i, &inline_val, &flag)?
                    .parse()
                    .map_err(|_| "bad --max-bytes".to_string())?
            }
            "--click" => cli.params.click = Some(take_val(&mut i, &inline_val, &flag)?),
            "--submit" => cli.params.submit = Some(take_val(&mut i, &inline_val, &flag)?),
            "--fill" => {
                let v = take_val(&mut i, &inline_val, &flag)?;
                let (k, val) = v
                    .split_once('=')
                    .ok_or_else(|| "--fill expects C<id>=<value>".to_string())?;
                cli.params
                    .fills
                    .push((k.trim().to_string(), val.to_string()));
            }
            "--depth" => {
                cli.params.depth = take_val(&mut i, &inline_val, &flag)?
                    .parse()
                    .map_err(|_| "bad --depth".to_string())?
            }
            "--max-pages" => {
                cli.params.max_pages = take_val(&mut i, &inline_val, &flag)?
                    .parse()
                    .map_err(|_| "bad --max-pages".to_string())?
            }
            "--port" => {
                cli.port = take_val(&mut i, &inline_val, &flag)?
                    .parse()
                    .map_err(|_| "bad --port".to_string())?
            }
            "--max-results" => {
                cli.search_max = take_val(&mut i, &inline_val, &flag)?
                    .parse()
                    .map_err(|_| "bad --max-results".to_string())?
            }
            "--open" => {
                cli.search_open = Some(
                    take_val(&mut i, &inline_val, &flag)?
                        .parse()
                        .map_err(|_| "bad --open".to_string())?,
                )
            }
            "--top" => {
                cli.source_top = take_val(&mut i, &inline_val, &flag)?
                    .parse()
                    .map_err(|_| "bad --top".to_string())?
            }
            "--engine" => cli.search_engine = take_val(&mut i, &inline_val, &flag)?,
            "--page" => {
                cli.search_page = take_val(&mut i, &inline_val, &flag)?
                    .parse()
                    .map_err(|_| "bad --page".to_string())?
            }
            "--host" => cli.host = take_val(&mut i, &inline_val, &flag)?,
            "--serve-token" => cli.serve_token = Some(take_val(&mut i, &inline_val, &flag)?),
            "--serve-allow-private" | "--serve-allow-linklocal" => cli.serve_allow_private = true,
            "--jar" => cli.params.jar = Some(take_val(&mut i, &inline_val, &flag)?),
            "--filter" => cli
                .params
                .filters
                .push(take_val(&mut i, &inline_val, &flag)?),
            "--structured-only" => cli.params.structured_only = true,
            "--tables-json" => cli.params.tables_json = true,
            "--cache-dir" => {
                cli.params.cache_dir = Some(PathBuf::from(take_val(&mut i, &inline_val, &flag)?))
            }
            "--user-agent" => cli.params.user_agent = Some(take_val(&mut i, &inline_val, &flag)?),
            "--base" => {
                let v = take_val(&mut i, &inline_val, &flag)?;
                cli.base = Some(v.clone());
                cli.params.base = Some(v);
            }
            "--output" | "-o" => cli.output = Some(take_val(&mut i, &inline_val, &flag)?),
            _ => {
                if flag.starts_with('-') && flag.len() > 1 {
                    return Err(format!("unknown flag {}", flag));
                }
                cli.positional.push(arg);
            }
        }
        i += 1;
    }
    // decide command
    let known = [
        "fetch",
        "get",
        "open",
        "parse",
        "paste",
        "repl",
        "interactive",
        "crawl",
        "bench",
        "search",
        "source",
        "serve",
        "view",
        "tui",
        "cheatsheet",
        "help",
        "version",
    ];
    if cli.cmd.is_empty() {
        if let Some(first) = cli.positional.first() {
            if known.contains(&first.as_str()) {
                cli.cmd = cli.positional.remove(0);
            } else {
                cli.cmd = "fetch".into();
            }
        } else {
            cli.cmd = "help".into();
        }
    }
    if cli.cmd == "get" || cli.cmd == "open" {
        cli.cmd = "fetch".into();
    }
    Ok(cli)
}

fn run(cli: Cli) -> i32 {
    match cli.cmd.as_str() {
        "help" => {
            println!("{}", HELP);
            0
        }
        "version" => {
            println!("termagent {}", VERSION);
            0
        }
        "cheatsheet" | "learn" => {
            println!("{}", CHEATSHEET);
            0
        }
        "fetch" => {
            if cli.stdin || cli.clipboard {
                if let Some(pos) = cli.positional.first() {
                    if pos != "-" {
                        eprintln!("error: fetch --stdin/--clipboard takes no URL argument (use --base URL for relative links)\n\n{}", SHORT_HELP);
                        return 2;
                    }
                }
                return run_paste(&cli);
            }
            let mut params = cli.params.clone();
            params.url = match cli.positional.first() {
                Some(u) => u.clone(),
                None => {
                    eprintln!("error: fetch needs a URL\n\n{}", SHORT_HELP);
                    return 2;
                }
            };
            let want_fail = params.fail_on_http_error;
            match execute_fetch(&params) {
                Ok(out) => {
                    let status_bad = want_fail && output_status_bad(&out, &params);
                    if let Some(f) = &cli.output {
                        if let Err(e) = std::fs::write(f, &out) {
                            eprintln!("error writing {}: {}", f, e);
                            return 1;
                        }
                    } else {
                        let mut so = std::io::stdout();
                        let _ = so.write_all(out.as_bytes());
                        if !out.ends_with('\n') {
                            let _ = so.write_all(b"\n");
                        }
                        let _ = so.flush();
                    }
                    if status_bad {
                        1
                    } else {
                        0
                    }
                }
                Err(e) => {
                    print_error(&params, &e);
                    1
                }
            }
        }
        "parse" => run_parse(&cli),
        "paste" => run_paste(&cli),
        "repl" | "interactive" => run_repl(&cli),
        "crawl" => run_crawl(&cli),
        "bench" => run_bench(&cli),
        "search" => run_search(&cli),
        "source" => run_source(&cli),
        "serve" => run_serve(&cli),
        "view" | "tui" => {
            let mut params = cli.params.clone();
            if let Some(u) = cli.positional.first() {
                params.url = u.clone();
            }
            if params.url.is_empty() {
                eprintln!("error: view needs a URL\n\n{}", SHORT_HELP);
                return 2;
            }
            tui::run(&params)
        }
        other => {
            eprintln!("error: unknown command {}\n\n{}", other, SHORT_HELP);
            2
        }
    }
}

fn output_status_bad(out: &str, params: &FetchParams) -> bool {
    if params.resolved_format() != "json" {
        return false;
    }
    for key in ["\"status\":", "\"st\":"] {
        if let Some(pos) = out.find(key) {
            let rest = &out[pos + key.len()..];
            let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(code) = num.parse::<u32>() {
                return code >= 400;
            }
        }
    }
    false
}

fn print_error(params: &FetchParams, e: &str) {
    if params.resolved_format() == "json" {
        println!(
            "{{\"schema\":{},\"tool\":\"termagent\",\"url\":{},\"error\":{}}}",
            SCHEMA,
            json_str(&params.url),
            json_str(e)
        );
    } else {
        eprintln!("error: {}", e);
    }
}

fn looks_like_html(source: &str) -> bool {
    let sample: String = source
        .chars()
        .take(8192)
        .collect::<String>()
        .to_ascii_lowercase();
    if sample.contains("<!doctype")
        || sample.contains("<html")
        || sample.contains("<body")
        || sample.contains("<head")
    {
        return true;
    }
    let b = sample.as_bytes();
    let mut tags = 0usize;
    let mut i = 0usize;
    while i + 1 < b.len() {
        if b[i] == b'<' && (b[i + 1].is_ascii_alphabetic() || b[i + 1] == b'/' || b[i + 1] == b'!')
        {
            tags += 1;
            if tags >= 3 {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn markdown_outline(md: &str) -> Vec<extract::OutlineItem> {
    let mut out = Vec::new();
    for line in md.lines() {
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
            let text = line[hashes..].trim();
            if !text.is_empty() {
                out.push(extract::OutlineItem {
                    level: hashes as u8,
                    text: text.to_string(),
                });
            }
        }
    }
    out
}

/// Build a (result, page) pair from pasted/loaded source text: HTML is
/// parsed + extracted like a fetched page; anything else (markdown/plain
/// text) passes through as-is with a heading outline.
fn source_page(
    source: &str,
    base_url: &str,
    params: &FetchParams,
    display_url: &str,
) -> (FetchResult, Page) {
    let t0 = std::time::Instant::now();
    let (page, content_type) = if extract::looks_like_feed(source) {
        (feed_page(source, base_url), "application/xml")
    } else if looks_like_html(source) {
        let doc = html::parse(source);
        (
            extract::extract(&doc, base_url, &params.extract_opts()),
            "text/html",
        )
    } else {
        let md = clean_controls(source).trim_end().to_string();
        let tables = md
            .lines()
            .filter(|l| l.trim_start().starts_with('|'))
            .count();
        (
            Page {
                title: String::new(),
                description: String::new(),
                plain: md.clone(),
                markdown: md,
                outline: markdown_outline(source),
                links: Vec::new(),
                controls: Vec::new(),
                main_tag: "pasted-text".to_string(),
                dropped_dup_lines: 0,
                tables,
                structured: String::new(),
                tables_data: Vec::new(),
            },
            "text/plain; charset=utf-8",
        )
    };
    let res = FetchResult {
        requested_url: display_url.to_string(),
        final_url: display_url.to_string(),
        status: 200,
        content_type: content_type.into(),
        body: source.to_string(),
        body_bytes: source.as_bytes().to_vec(),
        from_cache: false,
        elapsed_ms: t0.elapsed().as_millis(),
        redirects: 0,
    };
    (res, page)
}

/// Read a whole file/stdin as text with charset sniffing (UTF-8 with
/// western fallback), so latin-1 pages piped through paste/parse don't
/// hard-fail with "stream did not contain valid UTF-8".
fn read_decoded_file(path: &str) -> std::io::Result<String> {
    Ok(decode_charset(&std::fs::read(path)?, None))
}

fn read_decoded_stdin() -> std::io::Result<String> {
    let mut b = Vec::new();
    std::io::stdin().read_to_end(&mut b)?;
    Ok(decode_charset(&b, None))
}

fn read_clipboard() -> Result<String, String> {
    let candidates: Vec<Vec<&str>> = vec![
        vec!["pbpaste"],
        vec!["wl-paste"],
        vec!["xclip", "-selection", "clipboard", "-o"],
        vec!["xsel", "--clipboard", "--output"],
        vec!["powershell", "-NoProfile", "-Command", "Get-Clipboard"],
    ];
    for cand in &candidates {
        if let Ok(out) = std::process::Command::new(cand[0])
            .args(&cand[1..])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).into_owned();
                if !s.is_empty() {
                    return Ok(s);
                }
            }
        }
    }
    Err("clipboard unavailable: no working pbpaste/wl-paste/xclip/xsel/powershell found (install one, or pipe stdin instead)".to_string())
}

fn emit_rendered(cli: &Cli, params: &FetchParams, res: &FetchResult, page: &Page) -> i32 {
    match render_output(params, res, page, &[]) {
        Ok(out) => {
            if let Some(f) = &cli.output {
                if let Err(e) = std::fs::write(f, &out) {
                    eprintln!("error writing {}: {}", f, e);
                    return 1;
                }
            } else {
                let mut so = std::io::stdout();
                let _ = so.write_all(out.as_bytes());
                if !out.ends_with('\n') {
                    let _ = so.write_all(b"\n");
                }
                let _ = so.flush();
            }
            0
        }
        Err(e) => {
            print_error(params, &e);
            1
        }
    }
}

fn run_parse(cli: &Cli) -> i32 {
    let mut params = cli.params.clone();
    let path = cli
        .positional
        .first()
        .cloned()
        .unwrap_or_else(|| "-".to_string());
    if path != "-" && path.to_ascii_lowercase().ends_with(".pdf") {
        return match std::fs::read(&path) {
            Ok(bytes) => {
                let base = cli
                    .base
                    .clone()
                    .unwrap_or_else(|| "https://local.invalid/".to_string());
                let (res, page) = pdf_result_page(bytes, &base, "application/pdf");
                params.url = path;
                emit_rendered(cli, &params, &res, &page)
            }
            Err(e) => {
                eprintln!("error reading {}: {}", path, e);
                1
            }
        };
    }
    let html = if path == "-" {
        match read_decoded_stdin() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error reading stdin: {}", e);
                return 1;
            }
        }
    } else {
        match read_decoded_file(&path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error reading {}: {}", path, e);
                return 1;
            }
        }
    };
    if html.trim().is_empty() {
        let mut p = params.clone();
        p.url = if path == "-" {
            "stdin".to_string()
        } else {
            path.clone()
        };
        print_error(&p, "empty input");
        return 1;
    }
    let base = cli
        .base
        .clone()
        .unwrap_or_else(|| "https://local.invalid/".to_string());
    let (res, page) = source_page(&html, &base, &params, &path);
    params.url = if path == "-" {
        "stdin".to_string()
    } else {
        path
    };
    emit_rendered(cli, &params, &res, &page)
}

/// `paste`: extract from stdin / a file / the clipboard without fetching.
/// Same rendering pipeline (budgets, chunks, sections, compact JSON) as
/// `fetch`, so an agent can pipe page HTML straight in at minimum tokens.
fn run_paste(cli: &Cli) -> i32 {
    let mut params = cli.params.clone();
    let (source, label) = if cli.clipboard {
        match read_clipboard() {
            Ok(s) => (s, "clipboard".to_string()),
            Err(e) => {
                params.url = "clipboard".to_string();
                print_error(&params, &e);
                return 1;
            }
        }
    } else if let Some(path) = cli.positional.first().filter(|x| x.as_str() != "-") {
        match read_decoded_file(path) {
            Ok(s) => (s, path.clone()),
            Err(e) => {
                params.url = path.clone();
                print_error(&params, &format!("error reading {}: {}", path, e));
                return 1;
            }
        }
    } else {
        match read_decoded_stdin() {
            Ok(s) => (s, "stdin".to_string()),
            Err(e) => {
                params.url = "stdin".to_string();
                print_error(&params, &format!("error reading stdin: {}", e));
                return 1;
            }
        }
    };
    if source.trim().is_empty() {
        params.url = label;
        print_error(
            &params,
            "paste: empty input (nothing on stdin/clipboard/file)",
        );
        return 1;
    }
    if source.len() > params.max_bytes {
        params.url = label;
        print_error(
            &params,
            &format!(
                "paste: input is {} bytes, over --max-bytes {}",
                source.len(),
                params.max_bytes
            ),
        );
        return 1;
    }
    let base = params
        .base
        .clone()
        .unwrap_or_else(|| "https://local.invalid/".to_string());
    let (res, page) = source_page(&source, &base, &params, &label);
    params.url = label;
    emit_rendered(cli, &params, &res, &page)
}

// ---------------------------------------------------------------- core fetch+render

fn is_probably_html(res: &FetchResult) -> bool {
    let ct = res.content_type.to_ascii_lowercase();
    if ct.contains("json") {
        return false;
    }
    if ct.contains("html") || ct.contains("xhtml") {
        return true;
    }
    let head: String = res
        .body
        .chars()
        .take(4000)
        .collect::<String>()
        .to_ascii_lowercase();
    head.contains("<html")
        || head.contains("<body")
        || head.contains("<!doctype")
        || head.contains("<p>")
        || head.contains("<div")
}

/// Strip C0 controls (keeping tab/newline; CR normalized to LF) from
/// raw-body text. Raw-body pages (pasted plain text, XML text, fallbacks)
/// bypass the HTML parser, so without this, binary garbage becomes
/// thousands of junk tokens.
fn clean_controls(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| *c == '\t' || *c == '\n' || !c.is_control())
        .collect()
}

fn plain_page(body: &str) -> Page {
    let cleaned = clean_controls(body);
    Page {
        title: String::new(),
        description: String::new(),
        markdown: cleaned.trim_end().to_string(),
        plain: cleaned.trim_end().to_string(),
        outline: Vec::new(),
        links: Vec::new(),
        controls: Vec::new(),
        main_tag: "raw-body".to_string(),
        dropped_dup_lines: 0,
        tables: 0,
        structured: String::new(),
        tables_data: Vec::new(),
    }
}

fn feed_page(body: &str, final_url: &str) -> Page {
    let cleaned = body.replace("<![CDATA[", "").replace("]]>", "");
    let doc = html::parse(&cleaned);
    extract::extract_feed(&doc, final_url)
}

fn pdf_result_page(bytes: Vec<u8>, final_url: &str, content_type: &str) -> (FetchResult, Page) {
    let (title, text) = pdf::extract_pdf(&bytes);
    let markdown = if text.trim().is_empty() {
        if crate::util::bytes_contain(&bytes, b"/Encrypt") {
            "(encrypted PDF — password-protected; text extraction unavailable)".to_string()
        } else {
            "(no extractable text in this PDF — scanned/image-only)".to_string()
        }
    } else {
        text
    };
    let page = Page {
        title,
        description: String::new(),
        plain: String::new(),
        markdown,
        outline: Vec::new(),
        links: Vec::new(),
        controls: Vec::new(),
        main_tag: "pdf".into(),
        dropped_dup_lines: 0,
        tables: 0,
        structured: String::new(),
        tables_data: Vec::new(),
    };
    let res = FetchResult {
        requested_url: final_url.to_string(),
        final_url: final_url.to_string(),
        status: 200,
        content_type: content_type.to_string(),
        body: String::from_utf8_lossy(&bytes).into_owned(),
        body_bytes: bytes,
        from_cache: false,
        elapsed_ms: 0,
        redirects: 0,
    };
    (res, page)
}

fn is_json_like(res: &FetchResult) -> bool {
    let ct = res.content_type.to_ascii_lowercase();
    if ct.contains("json") {
        return true;
    }
    let trimmed = res.body.trim();
    (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
}

fn svg_page(res: &FetchResult) -> Page {
    let doc = html::parse(&res.body);
    let mut texts: Vec<String> = Vec::new();
    let mut title = String::new();
    let mut stack: Vec<usize> = vec![0];
    while let Some(id) = stack.pop() {
        let node = &doc.nodes[id];
        let tag = &*node.tag;
        if matches!(tag, "title" | "text" | "tspan" | "desc") {
            let txt = collapse_ws(&doc.subtree_text(id, 24));
            let txt = txt.trim().to_string();
            if !txt.is_empty() {
                if tag == "title" && title.is_empty() {
                    title = txt.clone();
                }
                texts.push(txt);
            }
        }
        for &c in node.children.iter().rev() {
            stack.push(c);
        }
    }
    let mut pg = plain_page(&texts.join("\n"));
    pg.title = title;
    pg.main_tag = "svg".into();
    pg
}

fn page_from_result(res: &FetchResult, opts: &ExtractOpts) -> Page {
    if pdf::looks_like_pdf(&res.body_bytes, &res.content_type) {
        return pdf_result_page(
            res.body_bytes.clone(),
            &res.final_url.clone(),
            &res.content_type.clone(),
        )
        .1;
    }
    if extract::looks_like_feed(&res.body) {
        return feed_page(&res.body, &res.final_url);
    }
    if is_probably_html(res) {
        let doc = html::parse(&res.body);
        return extract::extract(&doc, &res.final_url, opts);
    }
    if is_json_like(res) {
        let mut pg = plain_page(&util::minify_json(&res.body));
        pg.main_tag = "json".into();
        return pg;
    }
    let ct = res.content_type.to_ascii_lowercase();
    if ct.contains("svg") || (res.body.trim_start().starts_with('<') && res.body.contains("<svg")) {
        return svg_page(res);
    }
    if let Some((fmt, dims)) = util::image_info(&res.body_bytes) {
        let dims_part = if dims.is_empty() {
            String::new()
        } else {
            format!(" {dims}")
        };
        let mut pg = plain_page(&format!(
            "Image: {fmt}{dims_part}, {} bytes (binary image not rendered)",
            res.body_bytes.len()
        ));
        pg.main_tag = "image".into();
        return pg;
    }
    if res.body.trim_start().starts_with('<') {
        // Generic XML (not a feed, not HTML): try the extractor, else textify.
        let doc = html::parse(&res.body);
        let pg = extract::extract(&doc, &res.final_url, opts);
        if est_tokens(&pg.markdown) >= 20 {
            return pg;
        }
        let text = collapse_ws(&doc.subtree_text(0, 256));
        let mut p2 = plain_page(text.trim());
        p2.main_tag = "xml".into();
        return p2;
    }
    plain_page(&res.body)
}

fn fetch_page(
    agent: &ureq::Agent,
    url: &str,
    params: &FetchParams,
    req: &Request,
) -> Result<(FetchResult, Page), String> {
    let res = fetch::fetch(agent, url, &params.fetch_opts(), req)?;
    let page = page_from_result(&res, &params.extract_opts());
    Ok((res, page))
}

/// Load a page from an http(s) URL **or** a local HTML file path.
/// Returns (result, extracted page, history key). Local files are parsed
/// offline; relative links resolve against params.base (default
/// https://local.invalid/, mirroring `parse`); the TUI maps those back
/// to sibling files when following links.
pub(crate) fn load_any(
    agent: &ureq::Agent,
    url: &str,
    params: &FetchParams,
    req: &Request,
) -> Result<(FetchResult, Page, String), String> {
    let is_url_like = url.contains("://");
    let lower = url.to_ascii_lowercase();
    let looks_like_file = lower.ends_with(".html")
        || lower.ends_with(".htm")
        || lower.ends_with(".xhtml")
        || lower.ends_with(".shtml");
    if !is_url_like && (std::path::Path::new(url).exists() || looks_like_file) {
        if lower.ends_with(".pdf") {
            let bytes = std::fs::read(url).map_err(|e| format!("error reading {}: {}", url, e))?;
            let base = params
                .base
                .clone()
                .unwrap_or_else(|| "https://local.invalid/".to_string());
            let (res, page) = pdf_result_page(bytes, &base, "application/pdf");
            return Ok((res, page, url.to_string()));
        }
        let html = read_decoded_file(url).map_err(|e| format!("error reading {}: {}", url, e))?;
        let explicit_base = params.base.clone();
        let base = explicit_base
            .clone()
            .unwrap_or_else(|| "https://local.invalid/".to_string());
        let doc = html::parse(&html);
        let page = extract::extract(&doc, &base, &params.extract_opts());
        let res = FetchResult {
            requested_url: base.clone(),
            final_url: explicit_base.unwrap_or_else(|| url.to_string()),
            status: 200,
            content_type: "text/html".into(),
            body_bytes: html.as_bytes().to_vec(),
            body: html,
            from_cache: false,
            elapsed_ms: 0,
            redirects: 0,
        };
        return Ok((res, page, url.to_string()));
    }
    let (res, page) = fetch_page(agent, url, params, req)?;
    Ok((res, page, url.to_string()))
}

enum FormPart {
    Text(String, String),
    File(String, String, String, Vec<u8>), // name, filename, content-type, bytes
}

fn guess_content_type(path: &str) -> String {
    let lower = path.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn disp_escape(s: &str) -> String {
    s.chars()
        .map(|c| {
            if matches!(c, '"' | '\r' | '\n') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

fn build_multipart(parts: &[FormPart], boundary: &str) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for part in parts {
        out.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
        match part {
            FormPart::Text(name, value) => {
                out.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                        disp_escape(name)
                    )
                    .as_bytes(),
                );
                out.extend_from_slice(value.as_bytes());
            }
            FormPart::File(name, filename, ct, data) => {
                out.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
                        disp_escape(name),
                        disp_escape(filename),
                        ct
                    )
                    .as_bytes(),
                );
                out.extend_from_slice(data);
            }
        }
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{}--\r\n", boundary).as_bytes());
    out
}

fn build_form_submission(
    page: &Page,
    page_url: &str,
    submit_id: &str,
    fills: &HashMap<String, String>,
) -> Result<(String, Request), String> {
    let submit = page
        .controls
        .iter()
        .find(|c| c.id == submit_id)
        .ok_or_else(|| {
            format!(
                "unknown control ref {} (page has {} controls)",
                submit_id,
                page.controls.len()
            )
        })?
        .clone();
    for id in fills.keys() {
        if !page.controls.iter().any(|c| c.id == *id) {
            return Err(format!("unknown control ref {} in --fill", id));
        }
    }
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut kinds: Vec<String> = Vec::new();
    for c in &page.controls {
        // Group by owning <form> identity (form_index), not (action, method):
        // two different forms may share both.
        if c.form_index != submit.form_index {
            continue;
        }
        if c.id == submit.id {
            if !c.name.is_empty() {
                pairs.push((
                    c.name.clone(),
                    fills.get(&c.id).cloned().unwrap_or_else(|| c.value.clone()),
                ));
                kinds.push(c.kind.clone());
            }
            continue;
        }
        if c.name.is_empty() {
            continue;
        }
        if matches!(c.kind.as_str(), "submit" | "button" | "reset" | "image") {
            continue;
        }
        if c.kind == "checkbox" || c.kind == "radio" {
            if let Some(v) = fills.get(&c.id) {
                // fill C3=false (or off/0/no) unchecks instead of sending a value
                if !matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "false" | "off" | "0" | "no"
                ) {
                    pairs.push((c.name.clone(), v.clone()));
                    kinds.push(c.kind.clone());
                }
            } else if c.checked {
                pairs.push((
                    c.name.clone(),
                    if c.value.is_empty() {
                        "on".to_string()
                    } else {
                        c.value.clone()
                    },
                ));
                kinds.push(c.kind.clone());
            }
            continue;
        }
        let v = fills.get(&c.id).cloned().unwrap_or_else(|| c.value.clone());
        pairs.push((c.name.clone(), v));
        kinds.push(c.kind.clone());
    }
    let encoded = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", pct_encode(k, true), pct_encode(v, true)))
        .collect::<Vec<_>>()
        .join("&");
    let action = submit
        .action
        .clone()
        .unwrap_or_else(|| page_url.to_string());
    let action = strip_fragment(&action);
    if submit.method.eq_ignore_ascii_case("post") {
        let enctype = submit.enctype.to_ascii_lowercase();
        if enctype.contains("multipart") {
            let mut parts: Vec<FormPart> = Vec::new();
            for ((name, value), kind) in pairs.iter().zip(kinds.iter()) {
                if kind == "file" {
                    if let Some(path) = value.strip_prefix('@') {
                        let data = std::fs::read(path)
                            .map_err(|e| format!("error reading upload file {}: {}", path, e))?;
                        let filename = std::path::Path::new(path)
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "upload".to_string());
                        parts.push(FormPart::File(
                            name.clone(),
                            filename,
                            guess_content_type(path),
                            data,
                        ));
                    } else {
                        parts.push(FormPart::File(
                            name.clone(),
                            String::new(),
                            "application/octet-stream".into(),
                            Vec::new(),
                        ));
                    }
                } else {
                    parts.push(FormPart::Text(name.clone(), value.clone()));
                }
            }
            let boundary = format!(
                "----termagent{}",
                fnv_hex(&format!("{}:{}", action, parts.len()))
            );
            let body = build_multipart(&parts, &boundary);
            Ok((
                action,
                Request::post_raw(body, format!("multipart/form-data; boundary={}", boundary)),
            ))
        } else if enctype.contains("json") {
            let mut obj: Vec<(String, String)> = Vec::new();
            for (k, v) in &pairs {
                if let Some(slot) = obj.iter_mut().find(|(ek, _)| ek == k) {
                    slot.1 = v.clone();
                } else {
                    obj.push((k.clone(), v.clone()));
                }
            }
            let body = format!(
                "{{{}}}",
                obj.iter()
                    .map(|(k, v)| format!("{}:{}", json_str(k), json_str(v)))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            Ok((
                action,
                Request::post_raw(body.into_bytes(), "application/json".into()),
            ))
        } else {
            Ok((action, Request::post_form(encoded)))
        }
    } else {
        let mut u = action;
        if !encoded.is_empty() {
            u.push(if u.contains('?') { '&' } else { '?' });
            u.push_str(&encoded);
        }
        Ok((u, Request::get()))
    }
}

fn execute_fetch(params: &FetchParams) -> Result<String, String> {
    if params.click.is_some() && params.submit.is_some() {
        return Err("bad request: specify only one of --click or --submit".to_string());
    }
    let agent = fetch::make_agent(params.timeout);
    let mut notes: Vec<String> = Vec::new();
    let mut working_url = params.url.clone();
    let mut request = Request::get();

    if params.click.is_some() || params.submit.is_some() {
        let (res1, page1) = fetch_page(&agent, &params.url, params, &Request::get())?;
        if let Some(submit_id) = &params.submit {
            let fills: HashMap<String, String> = params.fills.iter().cloned().collect();
            let (url2, req2) = build_form_submission(&page1, &res1.final_url, submit_id, &fills)?;
            notes.push(format!("submitted {} -> {}", submit_id, url2));
            working_url = url2;
            request = req2;
        } else if let Some(click_id) = &params.click {
            let link = page1
                .links
                .iter()
                .find(|l| l.id == *click_id)
                .ok_or_else(|| {
                    format!(
                        "unknown link ref {} (page has {} links)",
                        click_id,
                        page1.links.len()
                    )
                })?;
            notes.push(format!("clicked {} -> {}", click_id, link.url));
            working_url = link.url.clone();
        }
    }

    let (res, page) = fetch_page(&agent, &working_url, params, &request)?;
    render_output(params, &res, &page, &notes)
}

/// Remove "[L#]" link markers (and one preceding space) from text.
/// Used by --no-links for pure-text reading output.
fn strip_link_refs(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'[' && i + 2 < b.len() && b[i + 1] == b'L' {
            let mut j = i + 2;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 2 && j < b.len() && b[j] == b']' {
                if out.ends_with(' ') && !out.ends_with("  ") {
                    out.pop();
                }
                i = j + 1;
                continue;
            }
        }
        let end = (i + util::utf8_len(b[i])).min(b.len());
        out.push_str(&s[i..end]);
        i = end;
    }
    out
}

pub(crate) fn refs_in_text(text: &str, page: &Page) -> Vec<extract::LinkRef> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out: Vec<extract::LinkRef> = Vec::new();
    let b = text.as_bytes();
    let mut i = 0usize;
    while i + 2 < b.len() {
        if b[i] == b'[' && b[i + 1] == b'L' {
            let mut j = i + 2;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 2 && j < b.len() && b[j] == b']' {
                let id = &text[i + 1..j];
                if seen.insert(id) {
                    if let Some(l) = page.links.iter().find(|l| l.id == id) {
                        out.push(l.clone());
                    }
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn diff_snapshot_path(params: &FetchParams, final_url: &str) -> Option<PathBuf> {
    if params.no_cache {
        return None;
    }
    let dir = params
        .cache_dir
        .clone()
        .unwrap_or_else(default_cache_dir)
        .join("diff");
    let flavor = if params.resolved_format() == "text" {
        "text"
    } else {
        "md"
    };
    let key = format!("{}\n{}\n{}", final_url, flavor, params.sections.join("\n"));
    Some(dir.join(format!("{}.md", fnv_hex(&key))))
}

fn min_kind_code(kind: &str) -> &'static str {
    match kind {
        "budget" => "b",
        "chunk" => "c",
        "find" => "q",
        "diff" => "d",
        "section" => "s",
        "tables" => "t",
        "outline" => "o",
        "links" => "l",
        "structured" => "j",
        _ => "f",
    }
}

/// Longest common prefix of all link URLs, cut at a '/' boundary.
/// Returns None when it would not pay for itself.
/// Dominant link directory ("https://host/path/") shared by the most links,
/// for prefix compression in min format. None when no group pays off.
fn common_link_base(links: &[extract::LinkRef]) -> Option<String> {
    if links.len() < 4 {
        return None;
    }
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for l in links {
        if let Some(i) = l.url.rfind('/') {
            *counts.entry(l.url[..=i].to_string()).or_insert(0) += 1;
        }
    }
    // Deterministic: most links wins; ties break to the lexicographically
    // smallest base (HashMap iteration order must never affect output).
    let (base, n) = counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))?;
    if n < 4 || base.len() < 12 {
        return None;
    }
    if n * base.len() < base.len() + 16 {
        return None;
    }
    Some(base)
}

/// Markdown pipe tables -> TSV rows (separator row dropped).
/// Fenced code blocks are left untouched.
fn tables_to_tsv(md: &str) -> String {
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in md.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            out_lines.push(line.to_string());
            continue;
        }
        if !in_fence && t.starts_with('|') && t.ends_with('|') && t.matches('|').count() >= 3 {
            let parts: Vec<&str> = t.split('|').collect();
            let cells = &parts[1..parts.len().saturating_sub(1)];
            let is_sep = !cells.is_empty()
                && cells.iter().all(|c| {
                    let c = c.trim();
                    !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':')
                });
            if is_sep {
                continue;
            }
            let joined: Vec<&str> = cells.iter().map(|c| c.trim()).collect();
            out_lines.push(joined.join("\t"));
        } else {
            out_lines.push(line.to_string());
        }
    }
    let mut out = out_lines.join("\n");
    if md.ends_with('\n') && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Tables as compact JSON: [ [ [cell, ...], ... ], ... ] (one array of
/// row arrays per table; header rows stay as row 0).
fn tables_json_text(tables: &[Vec<Vec<String>>]) -> String {
    if tables.is_empty() {
        return "(no tables on this page)".to_string();
    }
    let mut out = String::from("[");
    for (ti, tb) in tables.iter().enumerate() {
        if ti > 0 {
            out.push(',');
        }
        out.push('[');
        for (ri, row) in tb.iter().enumerate() {
            if ri > 0 {
                out.push(',');
            }
            out.push('[');
            for (ci, cell) in row.iter().enumerate() {
                if ci > 0 {
                    out.push(',');
                }
                out.push_str(&json_str(cell));
            }
            out.push(']');
        }
        out.push(']');
    }
    out.push(']');
    out
}

/// Case-insensitive substring search over bytes (needle must be ASCII).
fn find_ci_from(bytes: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > bytes.len() || bytes.len() < needle.len() {
        return None;
    }
    let mut i = from;
    while i + needle.len() <= bytes.len() {
        if bytes[i..i + needle.len()]
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// (script-tag count, inline script content bytes, external-src count) —
/// the mechanical footprint used for SPA-shell detection.
fn script_stats(body: &str) -> (usize, usize, usize) {
    let b = body.as_bytes();
    let (mut count, mut content, mut external) = (0usize, 0usize, 0usize);
    let mut i = 0usize;
    while let Some(p) = find_ci_from(b, b"<script", i) {
        count += 1;
        let gt = match b[p..].iter().position(|&c| c == b'>') {
            Some(o) => p + o,
            None => break,
        };
        if find_ci_from(&b[p..=gt], b"src", 0).is_some() {
            external += 1;
            i = gt + 1;
        } else {
            match find_ci_from(b, b"</script", gt + 1) {
                Some(e) => {
                    content += e - (gt + 1);
                    i = e + 9;
                }
                None => {
                    content += b.len() - (gt + 1);
                    break;
                }
            }
        }
    }
    (count, content, external)
}

fn has_js_mount(body: &str) -> bool {
    let b = body.as_bytes();
    [
        "id=\"root\"",
        "id='root'",
        "id=\"app\"",
        "id='app'",
        "id=\"__next\"",
        "id='__next'",
        "id=\"ember-app\"",
    ]
    .iter()
    .any(|n| find_ci_from(b, n.as_bytes(), 0).is_some())
}

/// Mechanical JS-shell signal: real HTML pages whose extracted text is
/// thin (<400 chars) while scripts dominate are usually SPA shells whose
/// substance needs JavaScript. Embedded-data rescue already ran by this
/// point, so a hint here means no embedded data was found either.
fn js_shell_hint(page: &Page, res: &FetchResult) -> Option<String> {
    if matches!(
        page.main_tag.as_str(),
        "embedded-data" | "feed" | "raw-body" | "pasted-text" | "pdf"
    ) {
        return None;
    }
    if !res.content_type.to_ascii_lowercase().contains("html") {
        return None;
    }
    let static_chars = page.markdown.chars().count();
    if static_chars >= 400 {
        return None;
    }
    let (nscripts, script_bytes, external) = script_stats(&res.body);
    let mount = has_js_mount(&res.body);
    let js_heavy = script_bytes > 20_000 || (mount && (script_bytes > 2_000 || external > 0));
    if js_heavy {
        Some(format!(
            "possible JS-rendered page: {} static chars vs {} script tags ({}KB inline) — substance may need JavaScript; no embedded data found",
            static_chars,
            nscripts,
            script_bytes / 1024
        ))
    } else {
        None
    }
}

fn render_output(
    params: &FetchParams,
    res: &FetchResult,
    page: &Page,
    notes: &[String],
) -> Result<String, String> {
    let format = params.resolved_format();
    let plain_owned: String;
    let source: &str = if format == "text" {
        plain_owned = if page.plain.is_empty() {
            extract::strip_markdown(&page.markdown)
        } else {
            page.plain.clone()
        };
        &plain_owned
    } else {
        &page.markdown
    };

    let mut kind = "full".to_string();
    let content: Option<String>;
    let mut truncated = false;
    let mut matches: Option<usize> = None;
    let mut changed: Option<bool> = None;
    let mut chunk_used: Option<usize> = None;

    // Optional --section slicing happens before every other mode (query /
    // diff / chunk / budget / tables then operate on the sliced text).
    // Repeated --section flags slice several headings from ONE fetch
    // (local slicing — strictly better than refetching per heading).
    let mut section_found = true;
    let mut sections_found: usize = 0;
    let working_owned: String;
    let working: &str = if params.sections.is_empty() {
        source
    } else {
        let mut parts: Vec<String> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        for sec in &params.sections {
            match extract::slice_section(source, sec) {
                Some(s) => parts.push(s),
                None => missing.push(sec.clone()),
            }
        }
        sections_found = parts.len();
        section_found = !parts.is_empty();
        if parts.is_empty() {
            let heads: Vec<String> = page
                .outline
                .iter()
                .take(30)
                .map(|o| format!("{} {}", "#".repeat(o.level as usize), o.text))
                .collect();
            let names: Vec<String> = missing.iter().map(|x| format!("{:?}", x)).collect();
            working_owned = if heads.is_empty() {
                format!(
                    "section {} not found (page has no headings)",
                    names.join(", ")
                )
            } else {
                format!(
                    "section {} not found. Available headings:\n{}",
                    names.join(", "),
                    heads.join("\n")
                )
            };
        } else {
            working_owned = parts.join("\n");
        }
        &working_owned
    };

    // Chunk count without building the chunks (built only for chunk/budget).
    let mut total_chunks = extract::count_chunks(working, params.chunk_size);

    // Tokens the md/text header (title + final URL lines) will occupy:
    // reserved inside --max-tokens so the whole printed body fits. JSON
    // reserves nothing here — the envelope is documented as extra.
    let budget_reserve = md_header_reserve(&format, page, res);

    if !params.sections.is_empty() && !section_found {
        kind = "section".into();
        content = Some(working.to_string());
    } else if params.links_only || format == "links" {
        kind = "links".into();
        content = None;
    } else if params.outline_only || format == "outline" {
        kind = "outline".into();
        if !params.sections.is_empty() {
            let mut in_fence = false;
            let mut lines: Vec<String> = Vec::new();
            for l in working.lines() {
                if l.starts_with("```") {
                    in_fence = !in_fence;
                } else if !in_fence && l.starts_with('#') {
                    lines.push(l.to_string());
                }
            }
            content = Some(lines.join("\n"));
        } else {
            let lines: Vec<String> = page
                .outline
                .iter()
                .map(|o| format!("{} {}", "#".repeat(o.level as usize), o.text))
                .collect();
            content = Some(lines.join("\n"));
        }
    } else if params.structured_only {
        kind = "structured".into();
        content = Some(if page.structured.is_empty() {
            "(no structured data (JSON-LD) on this page)".to_string()
        } else {
            page.structured.clone()
        });
    } else if params.tables_json {
        kind = "tables".into();
        content = Some(tables_json_text(&page.tables_data));
    } else if params.tables_only {
        let tbl = extract::table_lines(working);
        if let Some(q) = &params.query {
            kind = "find".into();
            let (ex, n) = find_excerpts(&tbl, q);
            matches = Some(n);
            content = Some(if n == 0 {
                format!("no matches for {:?}", q)
            } else {
                ex.trim_end().to_string()
            });
        } else {
            kind = "tables".into();
            content = Some(if tbl.is_empty() {
                "(no tables on this page)".to_string()
            } else {
                tbl
            });
        }
    } else if let Some(q) = &params.query {
        kind = "find".into();
        let (ex, n) = find_excerpts(working, q);
        matches = Some(n);
        content = Some(if n == 0 {
            format!("no matches for {:?}", q)
        } else {
            ex.trim_end().to_string()
        });
    } else if params.diff {
        kind = "diff".into();
        match diff_snapshot_path(params, &res.final_url) {
            Some(path) => {
                let old = std::fs::read_to_string(&path).ok();
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&path, working);
                match old {
                    None => {
                        content = Some(
                            "no previous snapshot stored (this fetch primes the next --diff)\n"
                                .to_string(),
                        )
                    }
                    Some(old_text) => {
                        let d = diff_texts(&old_text, working);
                        changed = Some(d != "no changes\n");
                        content = Some(d);
                    }
                }
            }
            None => content = Some("diff disabled by --no-cache (no snapshot store)\n".to_string()),
        }
    } else if let Some(n) = params.chunk {
        kind = "chunk".into();
        let chunks = chunk_markdown(working, params.chunk_size);
        total_chunks = chunks.len();
        if n == 0 || n > total_chunks {
            return Err(format!(
                "bad request: chunk {} out of range (page has {} chunks of ~{} tokens)",
                n, total_chunks, params.chunk_size
            ));
        }
        chunk_used = Some(n);
        content = Some(chunks[n - 1].clone());
        truncated = total_chunks > 1;
    } else if let Some(budget) = params.max_tokens {
        kind = "budget".into();
        let chunks = chunk_markdown(working, params.chunk_size);
        total_chunks = chunks.len();
        // Budget semantics (see README): --max-tokens bounds the estimated
        // tokens of the returned CONTENT (the `content` field in JSON; the
        // whole body including title/URL header in md/text) under the
        // built-in estimator — not the JSON envelope (links/controls/title
        // metadata rides along, minimized by the min wire format). Cuts are
        // token-accurate: no chars-per-token guessing (that overshot ~4x
        // on CJK text). The final fit pass below re-enforces this for
        // every content kind, so --max-tokens also caps --query/--section
        // output instead of being silently ignored there.
        let cbudget = budget.saturating_sub(budget_reserve);
        let mut picked: Vec<String> = Vec::new();
        let mut used = 0usize;
        if cbudget == 0 {
            // Zero budget (or header alone eats it): zero content tokens.
            truncated = !working.trim().is_empty();
        } else {
            for (idx, c) in chunks.iter().enumerate() {
                let t = est_tokens(c);
                if used + t > cbudget {
                    truncated = true;
                    break;
                }
                used += t;
                picked.push(c.clone());
                if idx + 1 < chunks.len() && used >= cbudget {
                    truncated = true;
                    break;
                }
            }
            if picked.is_empty() && !chunks.is_empty() {
                // The first chunk alone exceeds the budget: emit it
                // token-truncated (final fit pass) instead of nothing —
                // and instead of the old unbounded first-chunk exemption.
                picked.push(chunks[0].clone());
                truncated = true;
            }
        }
        content = Some(picked.join("\n\n"));
    } else {
        if !params.sections.is_empty() {
            kind = "section".into();
        }
        content = Some(working.to_string());
    }

    let content = if params.no_links && kind != "links" {
        content.map(|c| strip_link_refs(&c))
    } else {
        content
    };

    // Final budget fit for every content kind (budget kind already picked
    // within budget; query/section/tables/full arrive here unfitted —
    // --max-tokens must cap those too rather than be silently ignored).
    // Measured on the JSON-escaped form for json output so escape
    // inflation cannot push the content payload over budget.
    let content = match (content, params.max_tokens) {
        (Some(c), Some(b)) => {
            let cb = b.saturating_sub(budget_reserve);
            if cb == 0 {
                truncated = truncated || !c.trim().is_empty();
                Some(String::new())
            } else {
                let fitted = fit_content_budget(&c, cb, format == "json");
                if fitted.len() != c.len() {
                    truncated = true;
                }
                Some(fitted)
            }
        }
        (c, _) => c,
    };

    let full_est = est_tokens(source);
    let raw_est = est_tokens(&res.body);
    let saved_pct = if raw_est > 0 && raw_est > full_est {
        (100 * (raw_est - full_est)) / raw_est
    } else {
        0
    };

    if format == "json" {
        let content_json = match &content {
            Some(c) => json_str(c),
            None => "null".to_string(),
        };
        let outline_items: Vec<extract::OutlineItem> = match kind.as_str() {
            "links" => Vec::new(),
            "find" | "chunk" | "budget" | "section" | "tables" => match &content {
                Some(c) => c
                    .lines()
                    .filter(|l| l.starts_with('#'))
                    .map(|l| {
                        let level = l.chars().take_while(|ch| *ch == '#').count() as u8;
                        extract::OutlineItem {
                            level,
                            text: l[level as usize..].trim().to_string(),
                        }
                    })
                    .collect(),
                None => Vec::new(),
            },
            _ => page.outline.clone(),
        };
        let outline_json: Vec<String> = outline_items
            .iter()
            .map(|o| format!("{{\"level\":{},\"text\":{}}}", o.level, json_str(&o.text)))
            .collect();
        // Token discipline: in recon/chunk/find/section/tables modes only ship
        // the refs actually used by the returned content (full-table sizes are
        // in links_in_page / controls_in_page).
        let effective_links: Vec<extract::LinkRef> = if params.no_links && kind.as_str() != "links"
        {
            Vec::new()
        } else {
            match kind.as_str() {
                "outline" => Vec::new(),
                "links" if !params.sections.is_empty() => refs_in_text(working, page),
                "find" | "chunk" | "budget" | "section" | "tables" => match &content {
                    Some(c) => refs_in_text(c, page),
                    None => Vec::new(),
                },
                _ => page.links.clone(),
            }
        };
        let links_json: Vec<String> = effective_links
            .iter()
            .map(|l| {
                format!(
                    "{{\"id\":{},\"text\":{},\"url\":{}}}",
                    json_str(&l.id),
                    json_str(if params.compact && l.text == l.url {
                        ""
                    } else {
                        &l.text
                    }),
                    json_str(&l.url)
                )
            })
            .collect();
        let controls_empty = kind.as_str() != "full";
        let controls_json: Vec<String> = if controls_empty {
            Vec::new()
        } else {
            page.controls
                .iter()
                .map(|c| {
                    let opts: Vec<String> = c.options.iter().map(|o| json_str(o)).collect();
                    // Hidden control values (e.g. CSRF tokens) stay in the
                    // Page for submission building but are never printed.
                    let shown_value = if c.kind == "hidden" { "[hidden]" } else { c.value.as_str() };
                    let base = format!(
                        "{{\"id\":{},\"kind\":{},\"name\":{},\"label\":{},\"value\":{},\"checked\":{},\"options\":[{}],\"method\":{},\"action\":{},\"form\":{}}}",
                        json_str(&c.id),
                        json_str(&c.kind),
                        json_str(&c.name),
                        json_str(&c.label),
                        json_str(shown_value),
                        c.checked,
                        opts.join(","),
                        json_str(&c.method),
                        match &c.action {
                            Some(a) => json_str(a),
                            None => "null".to_string(),
                        },
                        match c.form_index {
                            Some(i) => i.to_string(),
                            None => "null".to_string(),
                        }
                    );
                    if c.enctype.is_empty() {
                        base
                    } else {
                        format!("{},\"enctype\":{}}}", &base[..base.len() - 1], json_str(&c.enctype))
                    }
                })
                .collect()
        };
        let notes_json: Vec<String> = notes.iter().map(|n| json_str(n)).collect();
        let est = content.as_ref().map(|c| est_tokens(c)).unwrap_or(0);
        let mut hints: Vec<String> = Vec::new();
        if total_chunks > 1
            && chunk_used.is_none()
            && params.query.is_none()
            && !params.diff
            && !matches!(
                kind.as_str(),
                "outline" | "links" | "find" | "tables" | "structured"
            )
        {
            hints.push(format!(
                "read in pages: --chunk 1..{} ({} tokens each)",
                total_chunks, params.chunk_size
            ));
        }
        if params.max_tokens.is_none()
            && params.chunk.is_none()
            && full_est > 4000
            && !matches!(kind.as_str(), "outline" | "links")
        {
            hints.push("large page: use --max-tokens or --query to spend fewer tokens".to_string());
        }
        if controls_empty && !page.controls.is_empty() {
            hints.push(format!("page has {} form controls; fetch without --chunk/--max-tokens/--query/--diff to list C# refs", page.controls.len()));
        }
        if let Some(h) = js_shell_hint(page, res) {
            hints.push(h);
        }
        let min_mode =
            !params.full_json && (params.min || params.compact || !std::io::stdout().is_terminal());
        if min_mode {
            // ---- minimum-token wire format ("v":2) ----
            // Single-letter keys, documented defaults omitted, links/controls
            // as arrays, link URLs compressed against a shared prefix,
            // tables as TSV, duplicated leading title line stripped.
            let eff_content: Option<String> = content.as_ref().map(|c| {
                let mut s: &str = c.as_str();
                if !page.title.is_empty() {
                    let first = format!("# {}", page.title.trim());
                    if let Some(rest) = s.strip_prefix(&first) {
                        if let Some(rest2) = rest.strip_prefix('\n') {
                            s = rest2;
                        }
                    }
                }
                tables_to_tsv(s)
            });
            let est_min = eff_content.as_ref().map(|c| est_tokens(c)).unwrap_or(0);
            let mut f: Vec<String> = Vec::with_capacity(20);
            f.push("\"v\":2".to_string());
            f.push(format!("\"f\":{}", json_str(&res.final_url)));
            if res.status != 200 {
                f.push(format!("\"st\":{}", res.status));
            }
            if !page.title.is_empty() {
                f.push(format!("\"ti\":{}", json_str(&page.title)));
            }
            if !page.description.is_empty() {
                f.push(format!("\"de\":{}", json_str(&page.description)));
            }
            f.push(format!("\"k\":\"{}\"", min_kind_code(&kind)));
            if eff_content.is_some() {
                f.push(format!("\"et\":{}", est_min));
            }
            if full_est != est_min {
                f.push(format!("\"ft\":{}", full_est));
            }
            f.push(format!("\"rt\":{}", raw_est));
            if saved_pct != 0 {
                f.push(format!("\"sp\":{}", saved_pct));
            }
            if res.from_cache {
                f.push("\"cf\":1".to_string());
            }
            if res.redirects > 0 {
                f.push(format!("\"rd\":{}", res.redirects));
            }
            if total_chunks != 1 {
                f.push(format!("\"ch\":{}", total_chunks));
            }
            if let Some(n) = chunk_used {
                f.push(format!("\"cn\":{}", n));
            }
            if let Some(m) = matches {
                f.push(format!("\"m\":{}", m));
            }
            if changed == Some(true) {
                f.push("\"dc\":1".to_string());
            }
            if !params.sections.is_empty() {
                if params.sections.len() == 1 {
                    f.push(format!(
                        "\"s\":[{},{}]",
                        json_str(&params.sections[0]),
                        if section_found { 1 } else { 0 }
                    ));
                } else {
                    let names: Vec<String> = params.sections.iter().map(|s| json_str(s)).collect();
                    f.push(format!("\"ss\":[[{}],{}]", names.join(","), sections_found));
                }
            }
            if page.tables > 0 {
                f.push(format!("\"tb\":{}", page.tables));
            }
            if !page.structured.is_empty() && kind != "structured" {
                f.push(format!("\"sd\":{}", page.structured));
            }
            if page.dropped_dup_lines > 0 {
                f.push(format!("\"dd\":{}", page.dropped_dup_lines));
            }
            let lb = common_link_base(&effective_links);
            if let Some(b) = &lb {
                f.push(format!("\"lb\":{}", json_str(b)));
            }
            let mut li_count = 0usize;
            if !effective_links.is_empty() {
                let items: Vec<String> = effective_links
                    .iter()
                    .map(|l| {
                        let u: &str = match &lb {
                            Some(b) => l.url.strip_prefix(b.as_str()).unwrap_or(&l.url),
                            None => &l.url,
                        };
                        if l.text.is_empty() || l.text == l.url || kind != "links" {
                            format!("[{},{}]", json_str(&l.id), json_str(u))
                        } else {
                            format!(
                                "[{},{},{}]",
                                json_str(&l.id),
                                json_str(&l.text),
                                json_str(u)
                            )
                        }
                    })
                    .collect();
                li_count = items.len();
                f.push(format!("\"li\":[{}]", items.join(",")));
            }
            if !params.no_links && page.links.len() != li_count {
                f.push(format!("\"lp\":{}", page.links.len()));
            }
            let mut co_count = 0usize;
            if !controls_empty && !page.controls.is_empty() {
                let items: Vec<String> = page
                    .controls
                    .iter()
                    .map(|c| {
                        let opts: Vec<String> = c.options.iter().map(|o| json_str(o)).collect();
                        let shown = if c.kind == "hidden" {
                            "[hidden]"
                        } else {
                            c.value.as_str()
                        };
                        let mut item = format!(
                            "[{},{},{},{},{},{},[{}],{},{},{}]",
                            json_str(&c.id),
                            json_str(&c.kind),
                            json_str(&c.name),
                            json_str(&c.label),
                            json_str(shown),
                            if c.checked { 1 } else { 0 },
                            opts.join(","),
                            json_str(&c.method),
                            match &c.action {
                                Some(a) => json_str(a),
                                None => "null".to_string(),
                            },
                            match c.form_index {
                                Some(i) => i.to_string(),
                                None => "null".to_string(),
                            }
                        );
                        if !c.enctype.is_empty() {
                            item.pop();
                            item.push_str(&format!(",{}]", json_str(&c.enctype)));
                        }
                        item
                    })
                    .collect();
                co_count = items.len();
                f.push(format!("\"co\":[{}]", items.join(",")));
            }
            if page.controls.len() != co_count {
                f.push(format!("\"cp\":{}", page.controls.len()));
            }
            if !notes.is_empty() {
                let nj: Vec<String> = notes.iter().map(|n| json_str(n)).collect();
                f.push(format!("\"i\":[{}]", nj.join(",")));
            }
            if !hints.is_empty() {
                let hj: Vec<String> = hints.iter().map(|h| json_str(h)).collect();
                f.push(format!("\"h\":[{}]", hj.join(",")));
            }
            if let Some(c) = &eff_content {
                f.push(format!("\"c\":{}", json_str(c)));
            }
            return Ok(format!("{{{}}}\n", f.join(",")));
        }
        let minimal =
            (params.compact && !params.full_json) || matches!(kind.as_str(), "outline" | "links");
        let mut fields: Vec<String> = Vec::new();
        fields.push(format!("\"schema\":{}", SCHEMA));
        fields.push("\"tool\":\"termagent\"".to_string());
        fields.push(format!("\"url\":{}", json_str(&params.url)));
        if !minimal || res.final_url != params.url {
            fields.push(format!("\"final_url\":{}", json_str(&res.final_url)));
        }
        fields.push(format!("\"status\":{}", res.status));
        fields.push(format!("\"title\":{}", json_str(&page.title)));
        if !minimal || !page.description.is_empty() {
            fields.push(format!("\"description\":{}", json_str(&page.description)));
        }
        if !minimal {
            fields.push(format!("\"content_type\":{}", json_str(&res.content_type)));
            fields.push(format!("\"format\":{}", json_str(&format)));
        }
        fields.push(format!("\"kind\":{}", json_str(&kind)));
        fields.push(format!(
            "\"est_tokens\":{},\"full_est_tokens\":{},\"raw_est_tokens\":{},\"saved_pct\":{}",
            est, full_est, raw_est, saved_pct
        ));
        if minimal {
            fields.push(format!(
                "\"from_cache\":{},\"redirects\":{}",
                res.from_cache, res.redirects
            ));
        } else {
            fields.push(format!(
                "\"bytes\":{},\"ms\":{},\"from_cache\":{},\"redirects\":{}",
                res.body.len(),
                res.elapsed_ms,
                res.from_cache,
                res.redirects
            ));
        }
        if !minimal || chunk_used.is_some() {
            fields.push(format!(
                "\"chunks\":{},\"chunk\":{},\"chunk_size\":{},\"truncated\":{}",
                total_chunks,
                match chunk_used {
                    Some(n) => n.to_string(),
                    None => "null".to_string(),
                },
                params.chunk_size,
                truncated
            ));
        } else {
            fields.push(format!(
                "\"chunks\":{},\"truncated\":{}",
                total_chunks, truncated
            ));
        }
        if let Some(m) = matches {
            fields.push(format!("\"matches\":{}", m));
        }
        if let Some(ch) = changed {
            fields.push(format!("\"changed\":{}", ch));
        }
        if !params.sections.is_empty() {
            if params.sections.len() == 1 {
                fields.push(format!(
                    "\"section\":{},\"section_found\":{}",
                    json_str(&params.sections[0]),
                    section_found
                ));
            } else {
                let names: Vec<String> = params.sections.iter().map(|s| json_str(s)).collect();
                fields.push(format!(
                    "\"sections\":[{}],\"sections_found\":{}",
                    names.join(","),
                    sections_found
                ));
            }
        }
        if !minimal {
            fields.push(format!("\"main\":{}", json_str(&page.main_tag)));
        }
        if !minimal || page.dropped_dup_lines > 0 {
            fields.push(format!("\"dropped_dup_lines\":{}", page.dropped_dup_lines));
        }
        if !minimal || page.tables > 0 {
            fields.push(format!("\"tables\":{}", page.tables));
        }
        if !page.structured.is_empty() && kind != "structured" {
            fields.push(format!("\"structured\":{}", page.structured));
        }
        if !page.tables_data.is_empty() && !params.tables_json {
            fields.push(format!(
                "\"tables_data\":{}",
                tables_json_text(&page.tables_data)
            ));
        }
        // In minimum-token mode the headings are already inside `content`
        // for these kinds; the separate outline[] would only repeat them.
        let omit_outline = minimal
            && matches!(
                kind.as_str(),
                "full"
                    | "find"
                    | "chunk"
                    | "budget"
                    | "section"
                    | "tables"
                    | "outline"
                    | "structured"
            );
        if !omit_outline {
            fields.push(format!("\"outline\":[{}]", outline_json.join(",")));
        }
        fields.push(format!("\"links\":[{}]", links_json.join(",")));
        fields.push(format!("\"controls\":[{}]", controls_json.join(",")));
        fields.push(format!(
            "\"links_in_page\":{},\"controls_in_page\":{}",
            page.links.len(),
            page.controls.len()
        ));
        if !notes.is_empty() {
            fields.push(format!("\"interactions\":[{}]", notes_json.join(",")));
        }
        if !hints.is_empty() {
            let hj: Vec<String> = hints.iter().map(|h| json_str(h)).collect();
            fields.push(format!("\"hints\":[{}]", hj.join(",")));
        }
        fields.push(format!("\"content\":{}", content_json));
        let mut s = format!("{{\n{}\n}}\n", fields.join(",\n"));
        if minimal || !std::io::stdout().is_terminal() {
            // Structural compaction: content is already JSON-escaped, so
            // removing real '\n' bytes cannot corrupt string values. Piped
            // (agent) output is always compact; pretty JSON is TTY-only.
            s = s.replace('\n', "");
        }
        return Ok(s);
    }

    // md / text / outline / links rendering
    let mut out = String::new();
    if format == "md" {
        if !page.title.is_empty() {
            out.push_str(&format!("# {}\n", page.title.trim()));
        }
        out.push_str(&format!("{}\n\n", res.final_url));
    } else if format == "text" && !page.title.is_empty() {
        out.push_str(&format!("{}\n{}\n\n", page.title.trim(), res.final_url));
    }
    match &content {
        None => {
            // links only (or links within --section)
            let print_links: Vec<extract::LinkRef> = if !params.sections.is_empty() {
                refs_in_text(working, page)
            } else {
                page.links.clone()
            };
            for l in &print_links {
                let t = if l.text.is_empty() {
                    l.url.clone()
                } else {
                    l.text.clone()
                };
                out.push_str(&format!("{} {} <{}>\n", l.id, t, l.url));
            }
        }
        Some(c) => {
            out.push_str(c);
            if !c.ends_with('\n') {
                out.push('\n');
            }
            if truncated && kind == "budget" {
                let note = format!(
                    "\n[truncated at ~{} tokens; {} chunks total — fetch --chunk N for the rest]\n",
                    params.max_tokens.unwrap_or(0),
                    total_chunks
                );
                // The footer is part of the printed body: keep the whole
                // output inside --max-tokens (shorter marker if the full
                // note would overshoot).
                match params.max_tokens {
                    Some(b) if b > 0 && est_tokens(&format!("{}{}", out, note)) > b => {
                        let short = "\n[truncated]\n";
                        if est_tokens(&format!("{}{}", out, short)) <= b {
                            out.push_str(short);
                        }
                    }
                    _ => out.push_str(&note),
                }
            }
            if format == "md" && kind != "links" {
                let refs = refs_in_text(c, page);
                if !refs.is_empty() {
                    // Under --max-tokens the appendix must fit too: stop
                    // appending ref lines once the running estimate would
                    // exceed the budget (header reserve already counted
                    // in `content`'s fit; the running total here is a
                    // conservative per-line sum of ceil'd estimates).
                    let cap = params.max_tokens;
                    let mut running = cap.map(|_| est_tokens(&out));
                    let mut shown = String::new();
                    for l in &refs {
                        let line = format!("{} <{}>\n", l.id, l.url);
                        if let (Some(b), Some(r)) = (cap, running.as_mut()) {
                            let lt = est_tokens(&line);
                            if *r + lt > b {
                                break;
                            }
                            *r += lt;
                        }
                        shown.push_str(&line);
                    }
                    if !shown.is_empty() {
                        out.push_str("\nRefs:\n");
                        out.push_str(&shown);
                    }
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- repl

/// Read one REPL line with a hard byte cap. Returns None only on clean
/// EOF with no data. A line over `cap` bytes is truncated to `cap` and
/// the remainder of the line is drained (never buffered, never executed
/// as commands); the bool reports truncation. Lossy UTF-8: a multi-byte
/// char cut by the cap becomes U+FFFD instead of failing the line.
fn read_repl_line<R: std::io::BufRead>(reader: &mut R, cap: u64) -> Option<(String, bool)> {
    use std::io::BufRead as _;
    use std::io::Read as _;
    let mut buf: Vec<u8> = Vec::new();
    // cap content bytes + newline + 1 slack so an exactly-cap line still
    // arrives newline-terminated.
    let n = reader
        .by_ref()
        .take(cap + 2)
        .read_until(b'\n', &mut buf)
        .ok()?;
    if n == 0 {
        return None;
    }
    let terminated = buf.last() == Some(&b'\n');
    let content_len = if terminated { buf.len() - 1 } else { buf.len() };
    if content_len as u64 <= cap {
        return Some((String::from_utf8_lossy(&buf).into_owned(), false));
    }
    // Over cap: drain through the newline in bounded chunks.
    if !terminated {
        let mut sink: Vec<u8> = Vec::new();
        loop {
            sink.clear();
            match reader.by_ref().take(8192).read_until(b'\n', &mut sink) {
                Ok(0) => break,
                Ok(_) => {
                    if sink.last() == Some(&b'\n') {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }
    buf.truncate(cap as usize);
    Some((String::from_utf8_lossy(&buf).into_owned(), true))
}

fn run_repl(cli: &Cli) -> i32 {
    let mut params = cli.params.clone();
    if params.format.is_empty() || params.format == "json" {
        params.format = "md".to_string();
    }
    let agent = fetch::make_agent(params.timeout);
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    let mut reader = BufReader::new(stdin);
    let line_cap = params.max_bytes.max(1024) as u64;

    let mut history: Vec<String> = Vec::new();
    let mut hist_pos: usize = 0; // index of current in history (len = past end)
    let mut current: Option<(FetchResult, Page, String)> = None; // res, page, url
    let mut fills: HashMap<String, String> = HashMap::new();

    let open = |agent: &ureq::Agent,
                url: &str,
                p: &FetchParams,
                current: &mut Option<(FetchResult, Page, String)>,
                history: &mut Vec<String>,
                hist_pos: &mut usize,
                push: bool| {
        match fetch_page(agent, url, p, &Request::get()) {
            Ok((res, page)) => {
                let render_p = p.clone();
                match render_output(&render_p, &res, &page, &[]) {
                    Ok(out) => {
                        print!("{}", out);
                        if !out.ends_with('\n') {
                            println!();
                        }
                        if push {
                            history.truncate(*hist_pos);
                            history.push(url.to_string());
                            *hist_pos = history.len();
                        }
                        *current = Some((res, page, url.to_string()));
                    }
                    Err(e) => println!("error: {}", e),
                }
            }
            Err(e) => println!("error: {}", e),
        }
    };

    if let Some(u) = cli.positional.first() {
        open(
            &agent,
            u,
            &params,
            &mut current,
            &mut history,
            &mut hist_pos,
            true,
        );
    }

    loop {
        if interactive {
            let label = match &current {
                Some((_, pg, _)) => {
                    let tt = pg.title.trim();
                    if tt.is_empty() {
                        "termagent".to_string()
                    } else {
                        tt.chars().take(28).collect::<String>()
                    }
                }
                None => "termagent".to_string(),
            };
            print!("{}> ", label);
            let _ = std::io::stdout().flush();
        }
        let line = match read_repl_line(&mut reader, line_cap) {
            None => break,
            Some((l, _truncated)) => l,
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let (cmd, rest) = match line.find(' ') {
            Some(i) => (line[..i].to_string(), line[i + 1..].trim().to_string()),
            None => (line.clone(), String::new()),
        };
        match cmd.as_str() {
            "quit" | "exit" | "q" => break,
            "help" => println!("commands: open <url> | text | md | json | outline | links | controls | chunk <n> | find <q> | section <heading[, heading2]>\n          tables | view (full-screen TUI) | paste | click <L#> | fill <C#> <value> | submit <C#> | back | forward | reload | parse <file> | cache-clear | search <words> [--open N] | source <words> [--top N]\n          jar [name|none] | login <url> | logout | save-session <name> | help | quit"),
            "open" | "goto" => {
                if rest.is_empty() {
                    println!("usage: open <url>");
                } else {
                    fills.clear();
                    open(&agent, &rest, &params, &mut current, &mut history, &mut hist_pos, true);
                }
            }
            "jar" => {
                if rest.is_empty() {
                    println!("jar: {}", params.jar.as_deref().unwrap_or("default"));
                } else if rest == "none" || rest == "default" {
                    params.jar = None;
                    println!("jar: default");
                } else {
                    params.jar = Some(rest.to_string());
                    println!("jar: {} (cookies persist per host in this jar)", rest);
                }
            }
            "save-session" => {
                if rest.is_empty() {
                    println!("usage: save-session <name>  (switches to a named cookie jar; cookies persist automatically)");
                } else {
                    params.jar = Some(rest.to_string());
                    println!("session jar: {} (cookies persist per host automatically; later fetches in this session use jar '{}')", rest, rest);
                }
            }
            "login" => {
                if rest.is_empty() {
                    println!("usage: login <url>  (opens the page; then fill <C#> <value> + submit <C#>; cookies persist in jar '{}')", params.jar.as_deref().unwrap_or("default"));
                } else {
                    fills.clear();
                    open(&agent, &rest, &params, &mut current, &mut history, &mut hist_pos, true);
                    println!("login flow: fill <C#> <value> then submit <C#> — session cookies persist in jar '{}'", params.jar.as_deref().unwrap_or("default"));
                }
            }
            "logout" => {
                let dir = params.cache_dir.clone().unwrap_or_else(default_cache_dir);
                let label = params.jar.as_deref().unwrap_or("default");
                if fetch::clear_jar(&dir, params.jar.as_deref()) {
                    println!("logged out: jar '{}' cleared", label);
                } else {
                    println!("jar '{}' was already empty", label);
                }
            }
            "search" => {
                let (q, open_n) = match rest.rsplit_once("--open") {
                    Some((before, after)) => (before.trim().to_string(), after.trim().parse::<usize>().ok()),
                    None => (rest.clone(), None),
                };
                let mut eng = String::new();
                let mut pg = 1usize;
                let mut qw: Vec<String> = Vec::new();
                {
                    let mut toks = q.split_whitespace();
                    while let Some(tk) = toks.next() {
                        match tk {
                            "--engine" => eng = toks.next().unwrap_or("").to_string(),
                            "--page" => pg = toks.next().and_then(|v| v.parse().ok()).unwrap_or(1),
                            other => qw.push(other.to_string()),
                        }
                    }
                }
                let q = qw.join(" ");
                if q.is_empty() {
                    println!("usage: search <words> [--open N] [--engine auto|ddg|bing|marginalia] [--page N]");
                } else {
                    match search_results(&params, &q, 10, &eng, pg.clamp(1, 10)) {
                        Ok(results) => {
                            for (i, r) in results.iter().enumerate() {
                                println!("R{}. {} — {}", i + 1, r.title, r.url);
                                if !r.snippet.is_empty() {
                                    println!("   {}", r.snippet);
                                }
                            }
                            if let Some(n) = open_n {
                                if n >= 1 && n <= results.len() {
                                    let u = results[n - 1].url.clone();
                                    fills.clear();
                                    open(&agent, &u, &params, &mut current, &mut history, &mut hist_pos, true);
                                } else {
                                    println!("no result R{}", n);
                                }
                            }
                        }
                        Err(e) => println!("error: {}", e),
                    }
                }
            }
            "source" => {
                let (q, top_n) = match rest.rsplit_once("--top") {
                    Some((before, after)) => (before.trim().to_string(), after.trim().parse::<usize>().ok()),
                    None => (rest.clone(), None),
                };
                if q.is_empty() {
                    println!("usage: source <words> [--top N]");
                } else {
                    let top = top_n.unwrap_or(3).clamp(1, 5);
                    let budget = params.max_tokens.unwrap_or(2000);
                    match gather_sources(&params, &q, top) {
                        Ok((pages, failed)) => {
                            let items = build_sources(&q, pages, budget);
                            for (i, it) in items.iter().enumerate() {
                                println!("S{}. {} — {}", i + 1, it.title, it.url);
                                println!("{}", it.content);
                            }
                            if failed > 0 {
                                println!("({} sources failed)", failed);
                            }
                            if items.is_empty() {
                                println!("no readable content");
                            }
                        }
                        Err(e) => println!("error: {}", e),
                    }
                }
            }
            "reload" => {
                if let Some((_, _, u)) = current.clone() {
                    let u = u.clone();
                    open(&agent, &u, &params, &mut current, &mut history, &mut hist_pos, false);
                } else {
                    println!("nothing open");
                }
            }
            "back" => {
                if hist_pos > 1 {
                    hist_pos -= 1;
                    let u = history[hist_pos - 1].clone();
                    open(&agent, &u, &params, &mut current, &mut history, &mut hist_pos, false);
                } else {
                    println!("no back entry");
                }
            }
            "forward" => {
                if hist_pos < history.len() {
                    let u = history[hist_pos].clone();
                    hist_pos += 1;
                    open(&agent, &u, &params, &mut current, &mut history, &mut hist_pos, false);
                } else {
                    println!("no forward entry");
                }
            }
            "text" | "md" | "json" | "outline" | "links" => {
                if let Some((res, page, _)) = &current {
                    let mut p = params.clone();
                    p.format = if cmd == "text" { "text".into() } else if cmd == "json" { "json".into() } else if cmd == "outline" { "outline".into() } else if cmd == "links" { "links".into() } else { "md".into() };
                    p.url = res.final_url.clone();
                    match render_output(&p, res, page, &[]) {
                        Ok(out) => print!("{}", out),
                        Err(e) => println!("error: {}", e),
                    }
                } else {
                    println!("nothing open");
                }
            }
            "controls" => {
                if let Some((_, page, _)) = &current {
                    for c in &page.controls {
                        println!("{} [{}] name={} label={:?} value={:?} {}", c.id, c.kind, c.name, c.label, if c.kind == "hidden" { "[hidden]" } else { c.value.as_str() }, if c.checked { "checked" } else { "" });
                    }
                    if page.controls.is_empty() {
                        println!("(no controls)");
                    }
                } else {
                    println!("nothing open");
                }
            }
            "chunk" => {
                if let Some((res, page, _)) = &current {
                    let mut p = params.clone();
                    p.format = "md".into();
                    p.url = res.final_url.clone();
                    p.chunk = rest.trim().parse::<usize>().ok();
                    if p.chunk.is_none() {
                        println!("usage: chunk <n>");
                    } else {
                        match render_output(&p, res, page, &[]) {
                            Ok(out) => print!("{}", out),
                            Err(e) => println!("error: {}", e),
                        }
                    }
                } else {
                    println!("nothing open");
                }
            }
            "find" => {
                if let Some((res, page, _)) = &current {
                    let mut p = params.clone();
                    p.format = "md".into();
                    p.url = res.final_url.clone();
                    p.query = Some(rest.clone());
                    match render_output(&p, res, page, &[]) {
                        Ok(out) => print!("{}", out),
                        Err(e) => println!("error: {}", e),
                    }
                } else {
                    println!("nothing open");
                }
            }
            "paste" => {
                // Read raw lines until a lone "." line (or EOF). Lets an
                // agent paste HTML/markdown straight into the session.
                let from_clipboard = rest.contains("clipboard");
                if interactive && !from_clipboard {
                    println!("pasting… finish with a lone '.' line");
                }
                let mut src = String::new();
                let mut paste_err: Option<String> = None;
                if from_clipboard {
                    match read_clipboard() {
                        Ok(s) => src = s,
                        Err(e) => paste_err = Some(e),
                    }
                } else {
                    loop {
                        match read_repl_line(&mut reader, line_cap) {
                            None => break,
                            Some((l, truncated)) => {
                                if l.trim() == "." {
                                    break;
                                }
                                if truncated {
                                    // Over-cap line: discard content but keep
                                    // consuming until "." so leftover lines
                                    // are never executed as REPL commands.
                                    if paste_err.is_none() {
                                        paste_err = Some(format!(
                                            "paste: line over --max-bytes {}",
                                            params.max_bytes
                                        ));
                                    }
                                } else if paste_err.is_none() && src.len() <= params.max_bytes {
                                    src.push_str(&l);
                                }
                            }
                        }
                    }
                }
                if let Some(e) = paste_err {
                    println!("error: {}", e);
                } else if src.trim().is_empty() {
                    println!("error: paste: empty input");
                } else if src.len() > params.max_bytes {
                    println!("error: paste: input over --max-bytes {}", params.max_bytes);
                } else {
                    let base = params.base.clone().unwrap_or_else(|| current.as_ref().map(|(r, _, _)| r.final_url.clone()).unwrap_or_else(|| "https://local.invalid/".to_string()));
                    let (res, page) = source_page(&src, &base, &params, "paste");
                    match render_output(&params, &res, &page, &[]) {
                        Ok(out) => print!("{}", out),
                        Err(e) => println!("error: {}", e),
                    }
                    current = Some((res, page, "paste".to_string()));
                    fills.clear();
                }
            }
            "section" => {
                if let Some((res, page, _)) = &current {
                    let mut p = params.clone();
                    p.format = "md".into();
                    p.url = res.final_url.clone();
                    p.sections = rest.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                    match render_output(&p, res, page, &[]) {
                        Ok(out) => print!("{}", out),
                        Err(e) => println!("error: {}", e),
                    }
                } else {
                    println!("nothing open");
                }
            }
            "tables" => {
                if let Some((res, page, _)) = &current {
                    let mut p = params.clone();
                    p.format = "md".into();
                    p.url = res.final_url.clone();
                    p.tables_only = true;
                    match render_output(&p, res, page, &[]) {
                        Ok(out) => print!("{}", out),
                        Err(e) => println!("error: {}", e),
                    }
                } else {
                    println!("nothing open");
                }
            }
            "view" => {
                let start_opt = match &current {
                    Some((_, _, k)) if k == "paste" => {
                        println!("pasted page: use text/md/json/find commands (view needs a URL or file)");
                        None
                    }
                    Some((_, _, u)) => Some(u.clone()),
                    None => None,
                };
                match start_opt {
                    Some(start) => {
                        if let Some((r2, p2, url2)) = tui::run_with_agent(&agent, &params, &start) {
                            history.truncate(hist_pos);
                            history.push(url2.clone());
                            hist_pos = history.len();
                            current = Some((r2, p2, url2));
                        }
                    }
                    None => {
                        if current.is_none() {
                            println!("nothing open");
                        }
                    }
                }
            }
            "click" => {
                if let Some((_, page, _)) = &current {
                    if let Some(link) = page.links.iter().find(|l| l.id == rest.trim()).cloned() {
                        fills.clear();
                        open(&agent, &link.url, &params, &mut current, &mut history, &mut hist_pos, true);
                    } else {
                        println!("unknown link ref {}", rest);
                    }
                } else {
                    println!("nothing open");
                }
            }
            "fill" => {
                let mut parts = rest.splitn(2, ' ');
                let id = parts.next().unwrap_or("").trim().to_string();
                let val = parts.next().unwrap_or("").to_string();
                if id.starts_with('C') {
                    match &current {
                        Some((_, pg, _)) => {
                            if pg.controls.iter().any(|c| c.id == id) {
                                fills.insert(id.clone(), val);
                                println!("filled");
                            } else {
                                println!("unknown control ref {}", id);
                            }
                        }
                        None => println!("nothing open"),
                    }
                } else {
                    println!("usage: fill <C#> <value>");
                }
            }
            "submit" => {
                if let Some((res, page, u)) = current.clone() {
                    match build_form_submission(&page, &res.final_url, rest.trim(), &fills) {
                        Ok((url2, req2)) => {
                            let _ = u;
                            match fetch_page(&agent, &url2, &params, &req2) {
                                Ok((r2, p2)) => {
                                    let rp = params.clone();
                                    match render_output(&rp, &r2, &p2, &[format!("submitted {}", rest.trim())]) {
                                        Ok(out) => print!("{}", out),
                                        Err(e) => println!("error: {}", e),
                                    }
                                    history.truncate(hist_pos);
                                    history.push(url2.clone());
                                    hist_pos = history.len();
                                    current = Some((r2, p2, url2));
                                }
                                Err(e) => println!("error: {}", e),
                            }
                        }
                        Err(e) => println!("error: {}", e),
                    }
                } else {
                    println!("nothing open");
                }
            }
            "parse" => {
                let html = match read_decoded_file(&rest) {
                    Ok(s) => s,
                    Err(e) => {
                        println!("error: {}", e);
                        continue;
                    }
                };
                let doc = html::parse(&html);
                let page = extract::extract(&doc, "https://local.invalid/", &params.extract_opts());
                let res = FetchResult {
                    requested_url: "https://local.invalid/".into(),
                    final_url: "https://local.invalid/".into(),
                    status: 200,
                    content_type: "text/html".into(),
                    body_bytes: html.as_bytes().to_vec(),
                    body: html,
                    from_cache: false,
                    elapsed_ms: 0,
                    redirects: 0,
                };
                match render_output(&params, &res, &page, &[]) {
                    Ok(out) => print!("{}", out),
                    Err(e) => println!("error: {}", e),
                }
                current = Some((res, page, "https://local.invalid/".into()));
            }
            "cache-clear" => {
                let dir = params.cache_dir.clone().unwrap_or_else(default_cache_dir);
                let n = fetch::clear_cache(&dir);
                println!("cleared {} cache files", n);
            }
            other => println!("unknown command: {} (try help)", other),
        }
    }
    0
}

// ---------------------------------------------------------------- crawl

struct CrawlItem {
    url: String,
    final_url: String,
    status: u16,
    title: String,
    est_tokens: usize,
    outline: Vec<extract::OutlineItem>,
    links: Vec<(String, String)>, // (url, anchor text)
    matches: Option<usize>,
    error: Option<String>,
}

fn sitemap_locs(body: &str) -> Option<Vec<String>> {
    if !body.contains("<urlset") && !body.contains("<sitemapindex") {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find("<loc>") {
        let after = &rest[i + 5..];
        match after.find("</loc>") {
            Some(j) => {
                out.push(after[..j].trim().to_string());
                rest = &after[j + 6..];
            }
            None => break,
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn count_ci(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let h = haystack.to_ascii_lowercase();
    let n = needle.to_ascii_lowercase();
    let mut count = 0usize;
    let mut from = 0usize;
    while let Some(i) = h[from..].find(&n) {
        count += 1;
        from += i + n.len();
    }
    count
}

fn crawl_item(agent: &ureq::Agent, params: &FetchParams, url: &str) -> CrawlItem {
    match fetch::fetch(agent, url, &params.fetch_opts(), &Request::get()) {
        Ok(res) => {
            let (page, links) = if let Some(locs) = sitemap_locs(&res.body) {
                let mut pg = plain_page(&res.final_url);
                pg.title = "sitemap".to_string();
                pg.markdown = format!("sitemap: {} urls", locs.len());
                pg.plain = pg.markdown.clone();
                (
                    pg,
                    locs.iter()
                        .map(|u| (strip_fragment(u), String::new()))
                        .collect(),
                )
            } else if is_probably_html(&res) {
                let doc = html::parse(&res.body);
                let main_page = extract::extract(&doc, &res.final_url, &params.extract_opts());
                // Discovery walks every anchor in the document (nav/header
                // included) so the site map sees hub pages; the reported
                // tokens/outline stay main-content only.
                let links = extract::all_anchor_links(&doc, &res.final_url);
                (main_page, links)
            } else {
                (plain_page(&res.body), Vec::new())
            };
            CrawlItem {
                url: url.to_string(),
                final_url: res.final_url.clone(),
                status: res.status,
                title: page.title.clone(),
                est_tokens: est_tokens(&page.markdown),
                matches: params.query.as_ref().map(|q| count_ci(&page.markdown, q)),
                outline: page.outline.iter().take(6).cloned().collect(),
                links,
                error: None,
            }
        }
        Err(e) => CrawlItem {
            url: url.to_string(),
            final_url: String::new(),
            status: 0,
            title: String::new(),
            est_tokens: 0,
            outline: Vec::new(),
            links: Vec::new(),
            matches: None,
            error: Some(e),
        },
    }
}

fn write_stdout(s: &str) {
    let mut so = std::io::stdout();
    let _ = so.write_all(s.as_bytes());
    if !s.ends_with('\n') {
        let _ = so.write_all(b"\n");
    }
    let _ = so.flush();
}

/// Search the web with multi-engine fallback and return parsed results.
/// `auto` walks ddg-html → ddg-lite → bing → marginalia, falling through on
/// transport errors, HTTP errors, and unparseable/empty pages alike; the
/// final error names what each engine did. Search requests bypass cache +
/// robots (they are user-triggered queries, not crawls) and are never cached.
///
/// Marginalia fetch sequence: the old interface is deterministic — a
/// first hit returns a bot-check page carrying an `sst=` token link, and
/// following it serves full results (old-UI markup). The new UI endpoint
/// load-balances flakily between full results and a no-results lite
/// interstitial, so it is only the fallback. Returns a labelled error.
fn marginalia_results(
    agent: &ureq::Agent,
    p: &FetchParams,
    query: &str,
    max: usize,
) -> Result<Vec<search::SearchResult>, String> {
    let old = format!(
        "https://old-search.marginalia.nu/search?query={}",
        pct_encode(query, true)
    );
    let parse = |body: &str| search::parse_marginalia(&html::parse(body), max);
    if let Ok(res) = fetch::fetch(agent, &old, &p.fetch_opts(), &Request::get()) {
        if res.status < 400 {
            let results = parse(&res.body);
            if !results.is_empty() {
                return Ok(results);
            }
            if let Some(tok) = sst_token(&res.body) {
                let u2 = format!("{}&sst={}", old, tok);
                if let Ok(r2) = fetch::fetch(agent, &u2, &p.fetch_opts(), &Request::get()) {
                    if r2.status < 400 {
                        let results2 = parse(&r2.body);
                        if !results2.is_empty() {
                            return Ok(results2);
                        }
                    }
                }
            }
        }
    }
    let new_url = search::search_url(query, search::Engine::Marginalia, 1);
    match fetch::fetch(agent, &new_url, &p.fetch_opts(), &Request::get()) {
        Ok(res) if res.status < 400 => {
            let results = parse(&res.body);
            if results.is_empty() {
                Err("marginalia: no parseable results".to_string())
            } else {
                Ok(results)
            }
        }
        Ok(res) => Err(format!("marginalia: http {}", res.status)),
        Err(e) => {
            let short: String = e.chars().take(80).collect();
            Err(format!("marginalia: {}", short.trim()))
        }
    }
}

fn sst_token(body: &str) -> Option<String> {
    let pos = body.find("sst=")? + 4;
    let tok: String = body[pos..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if tok.is_empty() {
        None
    } else {
        Some(tok)
    }
}

fn search_results(
    params: &FetchParams,
    query: &str,
    max: usize,
    engine: &str,
    page: usize,
) -> Result<Vec<search::SearchResult>, String> {
    let mut p = params.clone();
    p.no_cache = true;
    p.ignore_robots = true;
    let agent = fetch::make_agent(p.timeout);
    let chain: &[search::Engine] = match engine {
        "bing" => &[search::Engine::Bing],
        "ddg" => &[search::Engine::DdgHtml, search::Engine::DdgLite],
        "marginalia" => &[search::Engine::Marginalia],
        _ => &[
            search::Engine::DdgHtml,
            search::Engine::DdgLite,
            search::Engine::Bing,
            search::Engine::Marginalia,
        ],
    };
    let mut tried: Vec<String> = Vec::new();
    for eng in chain {
        let label = search::engine_name(*eng);
        if *eng == search::Engine::Marginalia {
            match marginalia_results(&agent, &p, query, max) {
                Ok(results) => return Ok(results),
                Err(e) => {
                    tried.push(e);
                    continue;
                }
            }
        }
        let url = search::search_url(query, *eng, page);
        let res = match fetch::fetch(&agent, &url, &p.fetch_opts(), &Request::get()) {
            Ok(r) => r,
            Err(e) => {
                let short: String = e.chars().take(80).collect();
                tried.push(format!("{}: {}", label, short.trim()));
                continue;
            }
        };
        if res.status >= 400 {
            tried.push(format!("{}: http {}", label, res.status));
            continue;
        }
        let doc = html::parse(&res.body);
        let results = match eng {
            search::Engine::Bing => search::parse_bing(&doc, max),
            _ => search::parse_results(&doc, max),
        };
        if !results.is_empty() {
            return Ok(results);
        }
        tried.push(format!("{}: no parseable results", label));
    }
    Err(format!(
        "search returned no results for {:?} (tried {}; engines blocked/down or no matches — try different words)",
        query,
        tried.join(", ")
    ))
}

fn render_search(params: &FetchParams, query: &str, results: &[search::SearchResult]) -> String {
    let fmt = if params.format.is_empty() {
        if std::io::stdout().is_terminal() {
            "text".to_string()
        } else {
            "json".to_string()
        }
    } else {
        params.format.clone()
    };
    if fmt == "text" || fmt == "md" {
        let mut out = format!("{} — {} results\n", query, results.len());
        for (i, r) in results.iter().enumerate() {
            out.push_str(&format!("R{}. {}\n   {}\n", i + 1, r.title, r.url));
            if !r.snippet.is_empty() {
                out.push_str(&format!("   {}\n", r.snippet));
            }
        }
        return out.trim_end().to_string();
    }
    let readable = params.full_json || (std::io::stdout().is_terminal() && !params.min);
    if readable {
        let items: Vec<String> = results
            .iter()
            .enumerate()
            .map(|(i, r)| {
                format!(
                    "{{\"id\":\"R{}\",\"title\":{},\"url\":{},\"snippet\":{}}}",
                    i + 1,
                    json_str(&r.title),
                    json_str(&r.url),
                    json_str(&r.snippet)
                )
            })
            .collect();
        format!(
            "{{\"schema\":{},\"tool\":\"termagent\",\"kind\":\"search\",\"query\":{},\"count\":{},\"results\":[{}]}}",
            SCHEMA,
            json_str(query),
            results.len(),
            items.join(",")
        )
    } else {
        let items: Vec<String> = results
            .iter()
            .map(|r| {
                format!(
                    "[{},{},{}]",
                    json_str(&r.title),
                    json_str(&r.url),
                    json_str(&r.snippet)
                )
            })
            .collect();
        let arr = format!("[{}]", items.join(","));
        format!(
            "{{\"v\":2,\"k\":\"e\",\"q\":{},\"et\":{},\"r\":{}}}",
            json_str(query),
            est_tokens(&arr),
            arr
        )
    }
}

fn run_search(cli: &Cli) -> i32 {
    let params = &cli.params;
    let query = cli.positional.join(" ");
    if query.trim().is_empty() {
        print_error(
            params,
            "search needs words: termagent search <query> [--max-results N] [--open N]",
        );
        return 1;
    }
    let max = cli.search_max.clamp(1, 20);
    let results = match search_results(
        params,
        &query,
        max,
        &cli.search_engine,
        cli.search_page.clamp(1, 10),
    ) {
        Ok(r) => r,
        Err(e) => {
            print_error(params, &e);
            return 1;
        }
    };
    if let Some(n) = cli.search_open {
        if n == 0 || n > results.len() {
            print_error(
                params,
                &format!("--open {} out of range ({} results)", n, results.len()),
            );
            return 1;
        }
        let mut p2 = params.clone();
        p2.url = results[n - 1].url.clone();
        let agent = fetch::make_agent(p2.timeout);
        return match fetch_page(&agent, &p2.url.clone(), &p2, &Request::get()) {
            Ok((res, page)) => match render_output(&p2, &res, &page, &[]) {
                Ok(out) => {
                    write_stdout(&out);
                    if p2.fail_on_http_error && res.status >= 400 {
                        1
                    } else {
                        0
                    }
                }
                Err(e) => {
                    print_error(&p2, &e);
                    1
                }
            },
            Err(e) => {
                print_error(&p2, &e);
                1
            }
        };
    }
    write_stdout(&render_search(params, &query, &results));
    0
}

struct SourcePage {
    title: String,
    url: String,
    markdown: String,
}

struct SourceItem {
    title: String,
    url: String,
    content: String,
}

/// The sourcing engine: search once, then fetch the top hits in parallel
/// (bounded workers, one pooled agent each — same pattern as crawl).
/// Returns successful pages in rank order plus the failure count.
fn gather_sources(
    params: &FetchParams,
    query: &str,
    top: usize,
) -> Result<(Vec<SourcePage>, usize), String> {
    let hits = search_results(params, query, top, "", 1)?;
    let urls: Vec<String> = hits.iter().map(|h| h.url.clone()).collect();
    const WORKERS: usize = 4;
    let worker_count = urls.len().clamp(1, WORKERS);
    let mut shards: Vec<Vec<(usize, String)>> = vec![Vec::new(); worker_count];
    for (idx, u) in urls.iter().enumerate() {
        shards[idx % worker_count].push((idx, u.clone()));
    }
    let mut indexed: Vec<(usize, Option<SourcePage>)> = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for shard in shards {
            if shard.is_empty() {
                continue;
            }
            let p = params.clone();
            handles.push(scope.spawn(move || {
                let agent = fetch::make_agent(p.timeout);
                shard
                    .iter()
                    .map(|(idx, u)| {
                        let r = fetch_page(&agent, u, &p, &Request::get()).ok().and_then(
                            |(res, page)| {
                                if res.status >= 400 {
                                    None
                                } else {
                                    Some(SourcePage {
                                        title: page.title,
                                        url: res.final_url,
                                        markdown: page.markdown,
                                    })
                                }
                            },
                        );
                        (*idx, r)
                    })
                    .collect::<Vec<_>>()
            }));
        }
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    });
    indexed.sort_by_key(|(idx, _)| *idx);
    let mut pages = Vec::new();
    let mut failed = 0usize;
    for (_, item) in indexed {
        match item {
            Some(pg) => pages.push(pg),
            None => failed += 1,
        }
    }
    if pages.is_empty() {
        return Err(format!(
            "all {} sources failed to fetch for {:?}",
            urls.len(),
            query
        ));
    }
    Ok((pages, failed))
}

fn window_around(s: &str, needle: &str, max_tokens: usize) -> String {
    if est_tokens(s) <= max_tokens {
        return s.to_string();
    }
    let n = needle.to_ascii_lowercase();
    if !n.is_empty() {
        if let Some(pos) = s.to_ascii_lowercase().find(&n) {
            // Token-cost window: up to ~half the budget before the match,
            // the rest after it — measured in tokens, not characters
            // (a chars-based window could cut the needle off entirely
            // on CJK text). `pos` is a byte index into the lowercased
            // copy; ASCII-lowering preserves byte offsets for the
            // ASCII needle case this searches for.
            let start = window_start_for_tokens(s, pos, max_tokens / 2);
            let win = truncate_to_tokens(&s[start..], max_tokens);
            return win.trim().to_string();
        }
    }
    trunc_to_est(s, max_tokens)
}

/// Strip find_excerpts line markers (">> 12: " / "   12: ") — pure token saving.
fn clean_excerpt(s: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for line in s.lines() {
        let after = line.trim_start_matches('>').trim_start();
        let digits: usize = after
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .map(|c| c.len_utf8())
            .sum();
        if digits > 0 && after[digits..].starts_with(": ") {
            out.push(&after[digits + 2..]);
        } else {
            out.push(line);
        }
    }
    out.join("\n")
}

fn trunc_to_est(s: &str, max_tokens: usize) -> String {
    if est_tokens(s) <= max_tokens {
        return s.to_string();
    }
    truncate_to_tokens(s, max_tokens).trim_end().to_string()
}

/// Estimated tokens of the md/text header lines render_output prepends
/// (title + final URL), reserved inside --max-tokens. Must mirror the
/// header construction in the md/text tail of render_output.
fn md_header_reserve(format: &str, page: &Page, res: &FetchResult) -> usize {
    let mut h = String::new();
    if format == "md" {
        if !page.title.is_empty() {
            h.push_str(&format!("# {}\n", page.title.trim()));
        }
        h.push_str(&format!("{}\n\n", res.final_url));
    } else if format == "text" && !page.title.is_empty() {
        h.push_str(&format!("{}\n{}\n\n", page.title.trim(), res.final_url));
    }
    est_tokens(&h)
}

/// Fit `content` into `budget` estimated tokens. With `json_escape`, the
/// measurement is taken on the JSON-escaped form so escape inflation
/// (\n, \", \\) cannot push the shipped payload over budget. Two shrink
/// passes (90%, then 80% of budget) converge in O(n) instead of the old
/// take(4*budget)-then-shrink-by-9/10 loop, which was O(n^2) in
/// estimator rescans and overshot on CJK until the loop ground it down.
fn fit_content_budget(content: &str, budget: usize, json_escape: bool) -> String {
    if budget == 0 {
        return String::new();
    }
    let measure = |s: &str| -> usize {
        if json_escape {
            est_tokens(&json_str(s))
        } else {
            est_tokens(s)
        }
    };
    if measure(content) <= budget {
        return content.to_string();
    }
    // Ratio iteration: escape inflation (escaped_est / raw_est) is roughly
    // content-stable, so target_raw = budget * raw / measured converges
    // in 1-3 O(n) passes even for newline-dense text (inflation ~2.4x),
    // where fixed 90%/80% passes still overshoot.
    let mut cur = content.to_string();
    for _ in 0..6 {
        let m = measure(&cur);
        if m <= budget {
            break;
        }
        let raw = est_tokens(&cur).max(1);
        let target = ((budget as f64 * raw as f64 / m as f64) * 0.97) as usize;
        let next = truncate_to_tokens(&cur, target.max(1));
        if next.len() >= cur.len() {
            // No progress (target already >= current raw size): force a
            // one-char drop so the loop always terminates.
            cur.pop();
        } else {
            cur = next;
        }
        if cur.is_empty() {
            break;
        }
    }
    cur
}

/// Allocate the total token budget across sources in rank order. Each page
/// contributes query excerpts when they match (full query, then its longest
/// term), else its head content — always trimmed to the remaining budget.
/// Remove duplicated excerpt lines (same long line twice = pure token
/// noise, however it arose: overlapping excerpt blocks or pages that
/// repeat a paragraph). Short/structural lines are always kept.
fn dedupe_excerpt(s: &str) -> String {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for line in s.lines() {
        if line.trim() == "---" {
            continue;
        }
        let key = line.trim();
        if key.chars().count() >= 24 && !seen.insert(key.to_string()) {
            continue;
        }
        out.push(line.to_string());
    }
    out.join("\n")
}

fn build_sources(query: &str, pages: Vec<SourcePage>, budget: usize) -> Vec<SourceItem> {
    let longest = query
        .split_whitespace()
        .max_by_key(|w| w.chars().count())
        .unwrap_or("");
    let mut used = 0usize;
    let mut out = Vec::new();
    let total_pages = pages.len();
    for (done, pg) in pages.into_iter().enumerate() {
        if used >= budget {
            break;
        }
        let (ex, m) = find_excerpts(&pg.markdown, query);
        let (mut content, needle) = if m > 0 {
            (clean_excerpt(&ex), query.to_string())
        } else if !longest.is_empty() && longest != query {
            let (ex2, m2) = find_excerpts(&pg.markdown, longest);
            if m2 > 0 {
                (clean_excerpt(&ex2), longest.to_string())
            } else {
                (pg.markdown.clone(), longest.to_string())
            }
        } else {
            (pg.markdown.clone(), query.to_string())
        };
        content = dedupe_excerpt(content.trim());
        if content.is_empty() {
            continue;
        }
        // Water-filling: each remaining source is guaranteed an equal share
        // of what's left, so an early greedy excerpt can't starve later hits.
        let pages_left = total_pages - done;
        let remaining = budget - used;
        let cap = remaining.div_ceil(pages_left.max(1));
        if est_tokens(&content) > cap {
            content = window_around(&content, &needle, cap);
        }
        if content.is_empty() {
            continue;
        }
        used += est_tokens(&content);
        out.push(SourceItem {
            title: pg.title,
            url: pg.url,
            content,
        });
    }
    out
}

fn render_source(params: &FetchParams, query: &str, items: &[SourceItem], failed: usize) -> String {
    let fmt = if params.format.is_empty() {
        if std::io::stdout().is_terminal() {
            "text".to_string()
        } else {
            "json".to_string()
        }
    } else {
        params.format.clone()
    };
    let total: usize = items.iter().map(|i| est_tokens(&i.content)).sum();
    if fmt == "text" || fmt == "md" {
        let mut out = format!(
            "{} — {} source{} ({} tok)\n",
            query,
            items.len(),
            if items.len() == 1 { "" } else { "s" },
            total
        );
        for (i, it) in items.iter().enumerate() {
            out.push_str(&format!(
                "\nS{}. {} — {}\n{}\n",
                i + 1,
                it.title,
                it.url,
                it.content
            ));
        }
        return out.trim_end().to_string();
    }
    let readable = params.full_json || (std::io::stdout().is_terminal() && !params.min);
    if readable {
        let arr: Vec<String> = items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                format!(
                    "{{\"id\":\"S{}\",\"title\":{},\"url\":{},\"est_tokens\":{},\"content\":{}}}",
                    i + 1,
                    json_str(&it.title),
                    json_str(&it.url),
                    est_tokens(&it.content),
                    json_str(&it.content)
                )
            })
            .collect();
        format!(
            "{{\"schema\":{},\"tool\":\"termagent\",\"kind\":\"source\",\"query\":{},\"count\":{},\"failed\":{},\"sources\":[{}]}}",
            SCHEMA,
            json_str(query),
            items.len(),
            failed,
            arr.join(",")
        )
    } else {
        let arr: Vec<String> = items
            .iter()
            .map(|it| {
                format!(
                    "[{},{},{}]",
                    json_str(&it.title),
                    json_str(&it.url),
                    json_str(&it.content)
                )
            })
            .collect();
        let failed_part = if failed > 0 {
            format!(",\"x\":{}", failed)
        } else {
            String::new()
        };
        format!(
            "{{\"v\":2,\"k\":\"u\",\"q\":{},\"et\":{},\"n\":{}{},\"s\":[{}]}}",
            json_str(query),
            total,
            items.len(),
            failed_part,
            arr.join(",")
        )
    }
}

fn run_source(cli: &Cli) -> i32 {
    let params = &cli.params;
    let query = cli.positional.join(" ");
    if query.trim().is_empty() {
        print_error(
            params,
            "source needs words: termagent source <query> [--top N] [--max-tokens N]",
        );
        return 1;
    }
    let top = cli.source_top.clamp(1, 5);
    let budget = params.max_tokens.unwrap_or(2000);
    match gather_sources(params, &query, top) {
        Ok((pages, failed)) => {
            let items = build_sources(&query, pages, budget);
            if items.is_empty() {
                print_error(
                    params,
                    &format!("no readable content from sources for {:?}", query),
                );
                return 1;
            }
            write_stdout(&render_source(params, &query, &items, failed));
            0
        }
        Err(e) => {
            print_error(params, &e);
            1
        }
    }
}

/// Wildcard match (`*` any run, `?` single char) over Unicode chars —
/// used by crawl --filter. Linear-time with backtracking.
fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn crawl_terms(query: &Option<String>) -> Vec<String> {
    match query {
        Some(q) => q
            .to_ascii_lowercase()
            .split_whitespace()
            .filter(|w| w.chars().count() >= 3)
            .map(|s| s.to_string())
            .collect(),
        None => Vec::new(),
    }
}

/// Priority for crawl frontier ordering (higher = fetched sooner):
/// same-domain first, query-term hits in URL/anchor text boost, depth
/// penalty keeps the walk breadth-leaning.
fn crawl_link_score(
    url: &str,
    anchor: &str,
    seed_origin: &str,
    depth: usize,
    terms: &[String],
) -> i64 {
    let mut s: i64 = 0;
    if origin_of(url) == seed_origin {
        s += 1000; // domain priority dominates term boosts (+25 each)
    }
    if !terms.is_empty() {
        let hay = format!(
            "{} {}",
            url.to_ascii_lowercase(),
            anchor.to_ascii_lowercase()
        );
        for term in terms {
            if hay.contains(term.as_str()) {
                s += 25;
            }
        }
    }
    s - (depth as i64) * 5
}

fn run_crawl(cli: &Cli) -> i32 {
    let seed = match cli.positional.first() {
        Some(u) => u.clone(),
        None => {
            eprintln!("error: crawl needs a URL");
            return 2;
        }
    };
    let params = cli.params.clone();
    let mut stdout = std::io::stdout().lock();
    crawl_core(&params, &seed, None, &mut |line: &str| {
        writeln!(stdout, "{}", line).is_ok()
    });
    0
}

/// Shared crawl engine (CLI JSONL + serve /crawl). `emit` receives one
/// JSON line per page and returns false to stop early (broken pipe).
fn crawl_core<F: FnMut(&str) -> bool>(
    params: &FetchParams,
    seed: &str,
    deadline: Option<std::time::Instant>,
    emit: &mut F,
) {
    let seed_origin = origin_of(seed);
    let query_terms = crawl_terms(&params.query);
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(strip_fragment(seed));
    let mut level: Vec<String> = vec![strip_fragment(seed)];
    let mut budget: usize = params.max_pages;

    let mut broken_pipe = false;
    for depth in 0..=params.depth {
        if level.is_empty() || budget == 0 {
            break;
        }
        // Overall deadline (serve mode): stop starting new levels once
        // it passes; lines already emitted are kept.
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            break;
        }
        let this_level: Vec<String> = level.into_iter().take(budget).collect();
        budget -= this_level.len();

        // Bounded parallelism: at most 8 workers per level, each with ONE
        // pooled agent reused across its shard (was: one thread + one agent
        // per URL). Results are re-ordered to input order for stable output.
        const WORKERS: usize = 8;
        let worker_count = this_level.len().clamp(1, WORKERS);
        let mut shards: Vec<Vec<(usize, String)>> = vec![Vec::new(); worker_count];
        for (idx, u) in this_level.iter().enumerate() {
            shards[idx % worker_count].push((idx, u.clone()));
        }
        let mut indexed: Vec<(usize, CrawlItem)> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for shard in shards {
                if shard.is_empty() {
                    continue;
                }
                let p = params.clone();
                handles.push(scope.spawn(move || {
                    let agent = fetch::make_agent(p.timeout);
                    shard
                        .iter()
                        .map(|(idx, u)| (*idx, crawl_item(&agent, &p, u)))
                        .collect::<Vec<_>>()
                }));
            }
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap_or_default())
                .collect()
        });
        indexed.sort_by_key(|(idx, _)| *idx);
        let results: Vec<CrawlItem> = indexed.into_iter().map(|(_, item)| item).collect();

        let mut next: Vec<(i64, String)> = Vec::new();
        for item in &results {
            if broken_pipe {
                break;
            }
            let outline_json: Vec<String> = item
                .outline
                .iter()
                .map(|o| format!("{{\"level\":{},\"text\":{}}}", o.level, json_str(&o.text)))
                .collect();
            let matches_part = match item.matches {
                Some(m) => format!(",\"matches\":{}", m),
                None => String::new(),
            };
            match &item.error {
                Some(e) => {
                    if !emit(&format!("{{\"url\":{},\"error\":{}}}", json_str(&item.url), json_str(e))) {
                        broken_pipe = true;
                    }
                }
                None => { if !emit(&format!(
                    "{{\"url\":{},\"final_url\":{},\"status\":{},\"title\":{},\"est_tokens\":{},\"links\":{},\"outline\":[{}]{}}}",
                    json_str(&item.url),
                    json_str(&item.final_url),
                    item.status,
                    json_str(&item.title),
                    item.est_tokens,
                    item.links.len(),
                    outline_json.join(","),
                    matches_part
                )) { broken_pipe = true; } }
            }
            for (l_url, l_text) in &item.links {
                if visited.insert(l_url.clone()) {
                    let host_ok = params.any_host || origin_of(l_url) == seed_origin;
                    let filter_ok = params.filters.is_empty()
                        || params.filters.iter().any(|f| glob_match(f, l_url));
                    if host_ok && filter_ok {
                        let s =
                            crawl_link_score(l_url, l_text, &seed_origin, depth + 1, &query_terms);
                        next.push((-s, l_url.clone()));
                    }
                }
            }
        }
        if broken_pipe {
            break;
        }
        next.sort(); // best score first; URL tiebreak keeps output deterministic
        level = next.into_iter().map(|(_, u)| u).collect();
        if std::io::stderr().is_terminal() {
            eprintln!("crawl: depth {} done, {} queued", depth, level.len());
        }
    }
}

// ---------------------------------------------------------------- bench

fn looks_like_file_path(s: &str) -> bool {
    if s.contains("://") {
        return false;
    }
    let l = s.to_ascii_lowercase();
    l.ends_with(".html")
        || l.ends_with(".htm")
        || l.ends_with(".xhtml")
        || l.ends_with(".shtml")
        || l.ends_with(".xml")
}

fn run_bench(cli: &Cli) -> i32 {
    if cli.positional.is_empty() {
        eprintln!("error: bench needs URLs or files");
        return 2;
    }
    let params = cli.params.clone();
    let agent = fetch::make_agent(params.timeout);
    let json = params.resolved_format() == "json";
    let mut failures = 0usize;
    for target in &cli.positional {
        let t0 = std::time::Instant::now();
        let (body, final_url, from_cache) = if PathBuf::from(target).exists() {
            match read_decoded_file(target) {
                Ok(s) => (s, target.clone(), false),
                Err(e) => {
                    failures += 1;
                    eprintln!("{}: error {}", target, e);
                    continue;
                }
            }
        } else if looks_like_file_path(target) {
            failures += 1;
            eprintln!(
                "{}: error reading file: not found (or pass a full URL)",
                target
            );
            continue;
        } else {
            let mut p = params.clone();
            p.no_cache = true;
            match fetch::fetch(&agent, target, &p.fetch_opts(), &Request::get()) {
                Ok(r) => {
                    let fc = r.from_cache;
                    let fu = r.final_url.clone();
                    (r.body, fu, fc)
                }
                Err(e) => {
                    failures += 1;
                    eprintln!("{}: error {}", target, e);
                    continue;
                }
            }
        };
        let doc = html::parse(&body);
        let page = extract::extract(&doc, &final_url, &params.extract_opts());
        let ms = t0.elapsed().as_micros() as f64 / 1000.0;
        let raw_t = est_tokens(&body);
        let out_t = est_tokens(&page.markdown);
        let saved = if raw_t > 0 && raw_t > out_t {
            (100 * (raw_t - out_t)) / raw_t
        } else {
            0
        };
        if json {
            println!(
                "{{\"url\":{},\"ms\":{:.3},\"bytes\":{},\"raw_est_tokens\":{},\"content_est_tokens\":{},\"saved_pct\":{},\"from_cache\":{},\"title\":{}}}",
                json_str(target),
                ms,
                body.len(),
                raw_t,
                out_t,
                saved,
                from_cache,
                json_str(&page.title)
            );
        } else {
            println!(
                "{:<60} {:>8.3} ms  raw {:>7} tok -> content {:>7} tok  saved {}%  {}",
                target, ms, raw_t, out_t, saved, page.title
            );
        }
    }
    if failures > 0 {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------- serve

fn parse_query(qs: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        m.insert(pct_decode(k), pct_decode(v));
    }
    m
}

fn query_flag(q: &HashMap<String, String>, key: &str) -> bool {
    match q.get(key) {
        None => false,
        Some(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
    }
}

fn query_usize(q: &HashMap<String, String>, key: &str) -> Result<Option<usize>, String> {
    match q.get(key) {
        None => Ok(None),
        Some(v) => v
            .trim()
            .parse::<usize>()
            .map(Some)
            .map_err(|_| format!("bad request: {} must be a non-negative integer", key)),
    }
}

/// Split a `fill=` value on UNESCAPED commas, keeping escape sequences
/// intact for `unescape_fill` (the colon split happens on the raw pair,
/// where an escaped `\:` in the value part is preserved by the same
/// scan: the FIRST unescaped ':' separates ref from value).
fn split_fill_pairs(v: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut escaped = false;
    for c in v.chars() {
        if escaped {
            cur.push('\\');
            cur.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == ',' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    if escaped {
        cur.push('\\');
    }
    out.push(cur);
    out
}

/// Split "Ref:value" on the first UNESCAPED ':' (a ref never contains
/// one; values may, escaped). Returns the whole string when none found.
/// (Kept tiny on purpose; see split_fill_pairs.)
fn fill_split_once(pair: &str) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (idx, c) in pair.char_indices() {
        match c {
            '\\' => escaped = !escaped,
            ':' if !escaped => return Some((&pair[..idx], &pair[idx + 1..])),
            _ => escaped = false,
        }
    }
    None
}

/// Resolve fill escapes: `\,` -> `,`, `\:` -> `:`, `\\` -> `\`.
/// A backslash before any other character is kept literally.
fn unescape_fill(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(n @ (',' | ':' | '\\')) => out.push(n),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn params_from_query(
    base: &FetchParams,
    q: &HashMap<String, String>,
) -> Result<FetchParams, String> {
    let mut p = base.clone();
    if let Some(u) = q.get("url") {
        p.url = u.clone();
    }
    if let Some(f) = q.get("format") {
        p.format = f.clone();
    } else if p.format.is_empty() {
        p.format = "json".into();
    }
    p.max_tokens = query_usize(q, "max_tokens")?;
    p.chunk = query_usize(q, "chunk")?;
    // Serve mode: remotely supplied resource knobs are clamped so one
    // client cannot pin a worker (huge timeout), force unbounded memory
    // (max_bytes), or wedge chunking (chunk_size=1 over a huge page
    // yields millions of chunks). Operator CLI values are untouched —
    // this map only carries remote input.
    if let Some(n) = query_usize(q, "chunk_size")? {
        // 0 keeps its downstream meaning ("default 1000"); other values
        // clamp to [1, 100_000].
        p.chunk_size = if n == 0 { 0 } else { n.clamp(1, 100_000) };
    }
    if let Some(n) = query_usize(q, "timeout")? {
        p.timeout = (n as u64).clamp(1, 300);
    }
    if let Some(n) = query_usize(q, "max_bytes")? {
        p.max_bytes = n.clamp(1, 32 * 1024 * 1024);
    }
    if let Some(v) = q.get("query") {
        p.query = Some(v.clone());
    }
    if q.contains_key("min") {
        p.min = query_flag(q, "min");
    }
    if q.contains_key("full_json") {
        p.full_json = query_flag(q, "full_json");
    }
    if q.contains_key("no_links") {
        p.no_links = query_flag(q, "no_links");
    }
    if let Some(v) = q.get("base") {
        p.base = Some(v.clone());
    }
    if let Some(v) = q.get("section") {
        // Comma-separated list mirrors repeated --section flags.
        p.sections = v
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(v) = q.get("jar") {
        if v.is_empty() || v == "default" {
            p.jar = None;
        } else {
            p.jar = Some(v.clone());
        }
    }
    p.tables_only = query_flag(q, "tables_only");
    if q.contains_key("compact") {
        p.compact = query_flag(q, "compact");
    } else if p.format == "json" {
        // API JSON defaults to minimum-token compact form.
        p.compact = true;
    }
    p.diff = query_flag(q, "diff");
    p.full = query_flag(q, "full");
    p.links_only = query_flag(q, "links_only");
    p.outline_only = query_flag(q, "outline_only");
    p.no_cache = query_flag(q, "no_cache");
    p.ignore_robots = query_flag(q, "ignore_robots");
    p.inline_links = query_flag(q, "inline_links");
    if query_flag(q, "no_images") {
        p.include_images = false;
    }
    if let Some(v) = q.get("click") {
        p.click = Some(v.clone());
    }
    if let Some(v) = q.get("submit") {
        p.submit = Some(v.clone());
    }
    if let Some(v) = q.get("fill") {
        // fill=C1:value,C2:value (comma separated, colon split).
        // A backslash escapes the separators (\, \: \\) so values may
        // contain literal commas/colons: fill=C1:a\,b\:c,C2:x.
        for pair in split_fill_pairs(v) {
            if let Some((k, val)) = fill_split_once(&pair) {
                p.fills.push((unescape_fill(k.trim()), unescape_fill(val)));
            }
        }
    }
    // JSON-body fills arrive as fill__<ref> keys (see handle_client)
    for (k, v) in q {
        if let Some(id) = k.strip_prefix("fill__") {
            p.fills.push((id.to_string(), v.clone()));
        }
    }
    // Stage 1.1: the serve API must never read local files. A fill value
    // starting with '@' is the CLI file-upload shorthand (build_form_submission
    // reads the file at that path). Reject it on every serve route (GET query,
    // POST form, JSON body) so a remote caller cannot use the serve API to
    // exfiltrate local files. CLI --fill keeps the '@path' upload behaviour.
    if let Some((id, _val)) = p.fills.iter().find(|(_, v)| v.starts_with('@')) {
        return Err(format!(
            "bad request: fill {} references a local file ('@'-prefixed value) which the serve API refuses; upload files via the CLI only",
            id
        ));
    }
    if p.full_json {
        // Explicit readable schema beats the API compact-by-default.
        p.compact = false;
    }
    Ok(p)
}

// ------------------------------------------------------------ strict JSON body reading (for POST /fetch)

/// Merge a JSON request body into the query map. The body must be
/// exactly one JSON object (`extract::parse_json_strict`): invalid JSON,
/// trailing garbage, repeated commas, or a non-object top level are an
/// error (caller answers 400). Fields keep the historical acceptance
/// matrix — strings for string params, numbers-or-numeric-strings for
/// numeric params, booleans-or-boolean-strings for flags, and a nested
/// "fills" object of string values (`fill__<ref>` keys). Lookup is by
/// parsed key, so a `"url"` inside a string value or a nested object can
/// never shadow the real top-level member.
fn serve_json_into_query(body: &str, query: &mut HashMap<String, String>) -> Result<(), String> {
    use extract::JVal;
    let parsed = extract::parse_json_strict(body).ok_or_else(|| "invalid JSON body".to_string())?;
    let obj = match &parsed {
        JVal::Obj(m) => m,
        _ => return Err("JSON body must be an object".to_string()),
    };
    let get = |key: &str| obj.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    for key in [
        "url", "format", "query", "section", "click", "submit", "fill", "q", "engine", "jar",
        "filter",
    ] {
        if let Some(JVal::Str(v)) = get(key) {
            query.entry(key.to_string()).or_insert_with(|| v.clone());
        }
    }
    for key in [
        "max_tokens",
        "chunk",
        "chunk_size",
        "timeout",
        "max_bytes",
        "max",
        "open",
        "top",
        "page",
        "depth",
        "max_pages",
    ] {
        // Accept numbers or numeric strings ("chunk":"999" ≡ ?chunk=999).
        let v = match get(key) {
            Some(JVal::Num(n)) => Some(n.clone()),
            Some(JVal::Str(s)) => Some(s.clone()),
            _ => None,
        };
        if let Some(v) = v {
            query.entry(key.to_string()).or_insert(v);
        }
    }
    for key in [
        "diff",
        "full",
        "links_only",
        "outline_only",
        "no_cache",
        "ignore_robots",
        "inline_links",
        "no_images",
        "compact",
        "tables_only",
        "min",
        "full_json",
        "no_links",
        "structured_only",
        "tables_json",
    ] {
        let v = match get(key) {
            Some(JVal::Bool(b)) => Some(b.to_string()),
            Some(JVal::Str(s)) => Some(s.clone()),
            _ => None,
        };
        if let Some(v) = v {
            query.entry(key.to_string()).or_insert(v);
        }
    }
    if let Some(JVal::Obj(fills)) = get("fills") {
        for (k, v) in fills {
            if let JVal::Str(sv) = v {
                query
                    .entry(format!("fill__{}", k))
                    .or_insert_with(|| sv.clone());
            }
        }
    }
    Ok(())
}

/// Map internal error strings to HTTP status: client errors (bad params,
/// invalid URL, unsupported scheme) are 400, everything else 502.
fn serve_error_code(e: &str) -> u16 {
    if e.starts_with("bad request:")
        || e.starts_with("invalid URL")
        || e.starts_with("unsupported scheme")
        || e.starts_with("missing ")
    {
        400
    } else {
        502
    }
}

fn http_response(code: u16, ctype: &str, body: &str) -> String {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        405 => "Method Not Allowed",
        403 => "Forbidden",
        404 => "Not Found",
        411 => "Length Required",
        413 => "Payload Too Large",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    };
    format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        code,
        reason,
        ctype,
        body.len(),
        body
    )
}

const MAX_HTTP_BODY: usize = 1_000_000;

/// Constant-time byte equality for token comparison: no early exit on
/// the first mismatching byte (length difference is folded into the
/// accumulator; serve tokens are fixed-length hex in practice).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u32;
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = if i < a.len() { a[i] } else { 0 };
        let y = if i < b.len() { b[i] } else { 0 };
        diff |= (x ^ y) as u32;
    }
    diff == 0
}

/// `serve` auth: when a token is configured, require it as
/// `Authorization: Bearer <t>` or `X-Termagent-Token: <t>`. The header
/// parser preserves value casing; only header NAMES are lowercased.
fn serve_token_ok(auth: &str, xtok: &str, expected: &str) -> bool {
    // The Authorization scheme "Bearer" is case-insensitive (RFC 7235),
    // but the token VALUE is compared case-sensitively (Stage 1.2 — it is
    // never lowercased, so "AbC" and "abc" are different tokens), in
    // constant time.
    let bearer = auth
        .split_once(' ')
        .and_then(|(scheme, rest)| {
            if scheme.eq_ignore_ascii_case("bearer") {
                Some(rest.trim())
            } else {
                None
            }
        })
        .unwrap_or("");
    (!bearer.is_empty() && ct_eq(bearer.as_bytes(), expected.as_bytes()))
        || (!xtok.trim().is_empty() && ct_eq(xtok.trim().as_bytes(), expected.as_bytes()))
}

/// Split a Host header value into (host, port). Handles IPv6 literals in
/// brackets (`[::1]:8787`) and a bare host with no port.
fn split_host_port(host_header: &str) -> (String, Option<u16>) {
    let h = host_header.trim();
    if let Some(rest) = h.strip_prefix('[') {
        // IPv6 literal: [addr] or [addr]:port
        if let Some(bracket_end) = rest.find(']') {
            let addr = &rest[..bracket_end];
            let after = &rest[bracket_end + 1..];
            let port = if let Some(p) = after.strip_prefix(':') {
                p.parse::<u16>().ok()
            } else {
                None
            };
            return (addr.to_string(), port);
        }
    }
    if let Some((h, p)) = h.rsplit_once(':') {
        // Only treat the last colon as host:port if the part after it is
        // a pure number (a bare IPv6 has no port and contains many colons).
        if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) {
            return (h.to_string(), p.parse::<u16>().ok());
        }
    }
    (h.to_string(), None)
}

/// True when a loopback host name/address is equivalent to the bound host.
/// Used to accept the common loopback aliases (127.0.0.1 / localhost / ::1)
/// regardless of which one the server was bound to.
fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// Validate the Host header against the address the server is bound to.
/// Accepts the bound host (with its port) and, when the bound host is a
/// loopback address, the other loopback aliases. Rejects anything else —
/// this stops Host-header injection / DNS-rebinding at the HTTP layer.
fn host_header_ok(host_header: &str, bound_host: &str, bound_port: u16) -> bool {
    if host_header.trim().is_empty() {
        return false;
    }
    // Hostnames are case-insensitive (RFC 4343); header values otherwise
    // keep their casing (serve tokens are case-sensitive).
    let host_header = host_header.trim().to_ascii_lowercase();
    let bound_host = bound_host.trim().to_ascii_lowercase();
    let host_header = host_header.as_str();
    let bound_host = bound_host.as_str();
    let (h, port) = split_host_port(host_header);
    // A missing port means the default HTTP port (80).
    let port_ok = match port {
        Some(p) => p == bound_port,
        None => bound_port == 80,
    };
    if !port_ok {
        return false;
    }
    if h == bound_host {
        return true;
    }
    // Loopback alias equivalence: bound to one loopback name, client used
    // another (all resolve to the same local interface).
    if is_loopback_host(bound_host) && is_loopback_host(&h) {
        return true;
    }
    false
}

/// Validate a cross-site Origin header. Returns true when the Origin is
/// absent (non-browser client such as curl — allowed) or when it is
/// same-origin with the request's Host header (same scheme, host and port).
fn origin_ok(origin: &str, host_header: &str) -> bool {
    let origin = origin.trim();
    if origin.is_empty() {
        return true; // no Origin: not a browser cross-site request
    }
    // Origin = scheme://host[:port][/path...]
    let (scheme, without_scheme) = match origin.split_once("://") {
        Some((s, rest)) => (s.to_ascii_lowercase(), rest),
        None => return false,
    };
    // Serve mode is HTTP-only; an Origin on a different scheme is cross-origin.
    if scheme != "http" {
        return false;
    }
    let authority = without_scheme.split('/').next().unwrap_or("");
    let (oh, op) = split_host_port(authority);
    let (hh, hp) = split_host_port(host_header);
    oh.eq_ignore_ascii_case(&hh) && op == hp
}

/// Read one HTTP line with a hard cap (bytes). Returns None on EOF/error.
/// An overlong line yields the sentinel "\u{1}TOO-LONG" so callers can
/// answer 400 instead of buffering unbounded attacker input.
fn read_line_capped(reader: &mut BufReader<TcpStream>, cap: u64) -> Option<String> {
    let mut s = String::new();
    match reader.by_ref().take(cap).read_line(&mut s) {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            if (s.len() as u64) >= cap && !s.ends_with('\n') {
                Some("\u{1}TOO-LONG".to_string())
            } else {
                Some(s)
            }
        }
    }
}

fn handle_client(
    mut stream: TcpStream,
    base_params: FetchParams,
    bound_host: &str,
    bound_port: u16,
) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(15)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let request_line = match read_line_capped(&mut reader, 8192) {
        Some(s) => s,
        None => return,
    };
    if request_line == "\u{1}TOO-LONG" {
        let _ = stream.write_all(
            http_response(400, "application/json", "{\"error\":\"header too large\"}").as_bytes(),
        );
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        let _ = stream.write_all(
            http_response(400, "application/json", "{\"error\":\"bad request\"}").as_bytes(),
        );
        return;
    }
    let method = parts[0].to_string();
    let target = parts[1].to_string();
    let mut content_length: Option<usize> = None;
    let mut content_length_bad = false;
    let mut chunked_body = false;
    let mut header_count: usize = 0;
    let mut content_type_hdr = String::new();
    let mut auth_hdr = String::new();
    let mut token_hdr = String::new();
    let mut host_hdr = String::new();
    let mut origin_hdr = String::new();
    loop {
        match read_line_capped(&mut reader, 8192) {
            None => break,
            Some(h) => {
                if h == "\u{1}TOO-LONG" {
                    let _ = stream.write_all(
                        http_response(400, "application/json", "{\"error\":\"header too large\"}")
                            .as_bytes(),
                    );
                    return;
                }
                let line = h.trim();
                if line.is_empty() {
                    break;
                }
                header_count += 1;
                if header_count > 256 {
                    let _ = stream.write_all(
                        http_response(400, "application/json", "{\"error\":\"too many headers\"}")
                            .as_bytes(),
                    );
                    return;
                }
                // Split on the FIRST ':': lowercase the header NAME only.
                // Values keep their original casing — the serve token is
                // compared case-sensitively, and lowercasing whole lines
                // (the old behaviour) silently accepted wrong-case tokens.
                // Host values are case-normalized at their comparison
                // sites (host_header_ok / origin_ok).
                let (name, value) = match line.split_once(':') {
                    Some((n, v)) => (n.trim().to_ascii_lowercase(), v.trim()),
                    None => continue,
                };
                match name.as_str() {
                    "content-length" => match value.parse::<usize>() {
                        Ok(n) => match content_length {
                            None => content_length = Some(n),
                            Some(prev) if prev != n => content_length_bad = true,
                            _ => {} // identical duplicate: harmless
                        },
                        Err(_) => content_length_bad = true,
                    },
                    "transfer-encoding" => {
                        if value.to_ascii_lowercase().contains("chunked") {
                            chunked_body = true;
                        }
                    }
                    "content-type" => content_type_hdr = value.to_string(),
                    "authorization" => auth_hdr = value.to_string(),
                    "x-termagent-token" => token_hdr = value.to_string(),
                    "host" => host_hdr = value.to_string(),
                    "origin" => origin_hdr = value.to_string(),
                    _ => {}
                }
            }
        }
    }
    if chunked_body {
        // 501: chunked request bodies are not implemented; silently
        // dropping the body and processing an empty one would be wrong.
        let _ = stream.write_all(
            http_response(
                501,
                "application/json",
                "{\"error\":\"chunked request body not supported; send Content-Length\"}",
            )
            .as_bytes(),
        );
        return;
    }
    if content_length_bad {
        let _ = stream.write_all(
            http_response(
                400,
                "application/json",
                "{\"error\":\"bad request: invalid or conflicting Content-Length\"}",
            )
            .as_bytes(),
        );
        return;
    }
    let content_length: usize = content_length.unwrap_or(0);
    if let Some(tok) = base_params.serve_token.as_deref() {
        if !serve_token_ok(&auth_hdr, &token_hdr, tok) {
            let _ = stream.write_all(http_response(401, "application/json", "{\"error\":\"unauthorized: pass Authorization: Bearer <token> or X-Termagent-Token: <token>\"}").as_bytes());
            return;
        }
    }
    // Stage 1.2: validate Host and Origin. A missing/foreign Host (Host-header
    // injection, DNS-rebinding at the HTTP layer) or a cross-site Origin
    // (browser CSRF-style request) is rejected. Non-browser clients that send
    // no Origin are allowed.
    if !host_header_ok(&host_hdr, bound_host, bound_port) {
        let _ = stream.write_all(
            http_response(
                400,
                "application/json",
                "{\"error\":\"bad request: unexpected Host header\"}",
            )
            .as_bytes(),
        );
        return;
    }
    if !origin_ok(&origin_hdr, &host_hdr) {
        let _ = stream.write_all(
            http_response(
                403,
                "application/json",
                "{\"error\":\"forbidden: cross-site Origin not allowed\"}",
            )
            .as_bytes(),
        );
        return;
    }
    if method != "GET" && method != "POST" {
        let _ = stream.write_all(
            http_response(
                405,
                "application/json",
                "{\"error\":\"method not allowed\"}",
            )
            .as_bytes(),
        );
        return;
    }
    if content_length > MAX_HTTP_BODY {
        let _ = stream.write_all(
            http_response(
                413,
                "application/json",
                "{\"error\":\"request body too large\"}",
            )
            .as_bytes(),
        );
        return;
    }
    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body_bytes).is_err() {
        let _ = stream.write_all(
            http_response(
                400,
                "application/json",
                "{\"error\":\"failed reading request body\"}",
            )
            .as_bytes(),
        );
        return;
    }
    let body_str = String::from_utf8_lossy(&body_bytes).into_owned();

    let (path, qs) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };
    let mut query = parse_query(&qs);
    let mut paste_source: Option<String> = None;
    if method == "POST" && !body_str.is_empty() {
        let trimmed = body_str.trim_start();
        if trimmed.starts_with('<')
            || (content_type_hdr.to_ascii_lowercase().contains("text/html")
                && looks_like_html(&body_str))
        {
            // Pasted page source (agent paste API): extract like `paste`.
            paste_source = Some(body_str.clone());
        } else if trimmed.starts_with('{') {
            // JSON body: strict-parse the whole document and merge the
            // known fields by parsed key. Invalid JSON (or a non-object
            // top level) is a 400 — never a substring guess.
            if let Err(e) = serve_json_into_query(&body_str, &mut query) {
                let _ = stream.write_all(
                    http_response(
                        400,
                        "application/json",
                        &format!("{{\"error\":{}}}", json_str(&e)),
                    )
                    .as_bytes(),
                );
                return;
            }
        } else {
            for (k, v) in parse_query(&body_str) {
                query.entry(k).or_insert(v);
            }
        }
    }
    // Form submission is state-changing (it POSTs data to a remote site);
    // a GET request must never trigger it. Reject GET /fetch with submit=<ref>.
    if method == "GET" && query.contains_key("submit") {
        let _ = stream.write_all(
            http_response(
                405,
                "application/json",
                "{\"error\":\"submit requires POST\"}",
            )
            .as_bytes(),
        );
        return;
    }
    let (code, ctype, resp_body): (u16, &str, String) = if path == "/health" {
        (
            200,
            "application/json",
            format!(
                "{{\"ok\":true,\"tool\":\"termagent\",\"schema\":{},\"version\":\"{}\"}}",
                SCHEMA, VERSION
            ),
        )
    } else if path == "/" {
        (
            200,
            "text/plain; charset=utf-8",
            "termagent — terminal browser for AI agents\n\nGET /health\nGET /fetch?url=<url>&format=json|md|text&max_tokens=<n>&chunk=<k>&query=<text>&section=<heading>&tables_only=1&diff=1&compact=1&min=1&full_json=1&no_links=1&links_only=1&outline_only=1&click=<L#>&submit=<C#>&fill=C1:value\nPOST /fetch (form body, JSON {\"url\":...}, or pasted HTML via Content-Type: text/html)\nGET /search?q=<words>&max=<n>&open=<R#>\nGET /source?q=<words>&top=<n>&max_tokens=<n>\n".to_string(),
        )
    } else if path == "/fetch" && paste_source.is_some() {
        let src = paste_source.as_deref().unwrap_or("");
        match params_from_query(&base_params, &query) {
            Err(e) => (
                400,
                "application/json",
                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
            ),
            Ok(p) => {
                let base = p
                    .base
                    .clone()
                    .unwrap_or_else(|| "https://local.invalid/".to_string());
                let (res, page) = source_page(src, &base, &p, "paste");
                let mut rp = p.clone();
                rp.url = "paste".to_string();
                match render_output(&rp, &res, &page, &[]) {
                    Ok(out) => {
                        let ct = if rp.format == "json" {
                            "application/json"
                        } else if rp.format == "text" {
                            "text/plain; charset=utf-8"
                        } else {
                            "text/markdown; charset=utf-8"
                        };
                        (200, ct, out)
                    }
                    Err(e) => (
                        serve_error_code(&e),
                        "application/json",
                        format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
                    ),
                }
            }
        }
    } else if path == "/fetch" {
        match params_from_query(&base_params, &query) {
            Err(e) => (
                400,
                "application/json",
                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
            ),
            Ok(p) => {
                if p.url.is_empty() {
                    (
                        400,
                        "application/json",
                        "{\"error\":\"missing url\"}".to_string(),
                    )
                } else {
                    match execute_fetch(&p) {
                        Ok(out) => {
                            let ct = if p.format == "json" {
                                "application/json"
                            } else if p.format == "text" {
                                "text/plain; charset=utf-8"
                            } else {
                                "text/markdown; charset=utf-8"
                            };
                            (200, ct, out)
                        }
                        Err(e) => {
                            let code = serve_error_code(&e);
                            (
                                code,
                                "application/json",
                                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
                            )
                        }
                    }
                }
            }
        }
    } else if path == "/search" {
        match params_from_query(&base_params, &query) {
            Err(e) => (
                400,
                "application/json",
                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
            ),
            Ok(p) => {
                let q = query.get("q").cloned().unwrap_or_default();
                if q.is_empty() {
                    (
                        400,
                        "application/json",
                        "{\"schema\":1,\"error\":\"missing q\"}".to_string(),
                    )
                } else {
                    let max: usize = query
                        .get("max")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(10)
                        .clamp(1, 20);
                    match search_results(
                        &p,
                        &q,
                        max,
                        query.get("engine").map(|s| s.as_str()).unwrap_or(""),
                        query.get("page").and_then(|v| v.parse().ok()).unwrap_or(1),
                    ) {
                        Err(e) => (
                            serve_error_code(&e),
                            "application/json",
                            format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
                        ),
                        Ok(results) => {
                            let open_raw = query.get("open");
                            let open_n = open_raw.and_then(|v| v.parse::<usize>().ok());
                            let open_bad = open_raw.is_some() && open_n.is_none();
                            let ct = if p.format == "text" {
                                "text/plain; charset=utf-8"
                            } else if p.format == "md" {
                                "text/markdown; charset=utf-8"
                            } else {
                                "application/json"
                            };
                            if open_bad
                                || open_n.map(|n| n == 0 || n > results.len()).unwrap_or(false)
                            {
                                (400, "application/json", format!("{{\"schema\":{},\"error\":\"open out of range ({} results)\"}}", SCHEMA, results.len()))
                            } else if let Some(n) = open_n {
                                let mut p2 = p.clone();
                                p2.url = results[n - 1].url.clone();
                                match execute_fetch(&p2) {
                                    Ok(out) => (200, ct, out),
                                    Err(e) => (
                                        serve_error_code(&e),
                                        "application/json",
                                        format!(
                                            "{{\"schema\":{},\"error\":{}}}",
                                            SCHEMA,
                                            json_str(&e)
                                        ),
                                    ),
                                }
                            } else {
                                (200, ct, render_search(&p, &q, &results))
                            }
                        }
                    }
                }
            }
        }
    } else if path == "/source" {
        match params_from_query(&base_params, &query) {
            Err(e) => (
                400,
                "application/json",
                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
            ),
            Ok(p) => {
                let q = query.get("q").cloned().unwrap_or_default();
                if q.is_empty() {
                    (
                        400,
                        "application/json",
                        "{\"schema\":1,\"error\":\"missing q\"}".to_string(),
                    )
                } else {
                    let top: usize = query
                        .get("top")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(3)
                        .clamp(1, 5);
                    let budget = p.max_tokens.unwrap_or(2000);
                    match gather_sources(&p, &q, top) {
                        Err(e) => (
                            serve_error_code(&e),
                            "application/json",
                            format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
                        ),
                        Ok((pages, failed)) => {
                            let items = build_sources(&q, pages, budget);
                            let ct = if p.format == "text" {
                                "text/plain; charset=utf-8"
                            } else if p.format == "md" {
                                "text/markdown; charset=utf-8"
                            } else {
                                "application/json"
                            };
                            (200, ct, render_source(&p, &q, &items, failed))
                        }
                    }
                }
            }
        }
    } else if path == "/crawl" {
        match params_from_query(&base_params, &query) {
            Err(e) => (
                400,
                "application/json",
                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
            ),
            Ok(mut p) => {
                let url = query.get("url").cloned().unwrap_or_default();
                if url.is_empty() {
                    (
                        400,
                        "application/json",
                        "{\"schema\":1,\"error\":\"missing url\"}".to_string(),
                    )
                } else {
                    if let Some(d) = query.get("depth").and_then(|v| v.parse::<usize>().ok()) {
                        p.depth = d.min(5);
                    }
                    if let Some(mp) = query.get("max_pages").and_then(|v| v.parse::<usize>().ok()) {
                        p.max_pages = mp.clamp(1, 200);
                    }
                    if let Some(f) = query.get("filter") {
                        p.filters = f
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                    }
                    // Serve mode buffers the NDJSON before answering:
                    // cap both the bytes held (4 MiB) and the wall-clock
                    // (120 s) so one client cannot grow memory or pin a
                    // worker with an endless crawl. (The CLI crawl streams
                    // to stdout and needs no cap.)
                    const CRAWL_SERVE_MAX_BYTES: usize = 4 * 1024 * 1024;
                    let crawl_deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(120);
                    let mut lines: Vec<String> = Vec::new();
                    let mut buffered: usize = 0;
                    let mut truncated = false;
                    crawl_core(&p, &url, Some(crawl_deadline), &mut |line: &str| {
                        if buffered + line.len() + 1 > CRAWL_SERVE_MAX_BYTES {
                            truncated = true;
                            return false;
                        }
                        buffered += line.len() + 1;
                        lines.push(line.to_string());
                        true
                    });
                    if truncated {
                        lines.push(format!(
                            "{{\"error\":\"crawl output truncated at {} bytes\"}}",
                            CRAWL_SERVE_MAX_BYTES
                        ));
                    } else if std::time::Instant::now() >= crawl_deadline {
                        lines.push("{\"error\":\"crawl timed out after 120s\"}".to_string());
                    }
                    (200, "application/x-ndjson", lines.join("\n"))
                }
            }
        }
    } else {
        (404, "application/json", "{\"error\":\"not found; routes: / /health /fetch?url=... /search?q=... /source?q=... /crawl?url=...\"}".to_string())
    };
    let _ = stream.write_all(http_response(code, ctype, &resp_body).as_bytes());
    let _ = stream.flush();
}

/// RAII decrement for the serve active-connection counter: dropping the
/// guard (normal return OR panic unwind) releases the slot, so a worker
/// that dies mid-request can never leak capacity.
struct ConnGuard(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Generate a random 256-bit serve token as 64 lowercase hex chars from
/// the OS CSPRNG (`/dev/urandom`). Returns None when no OS randomness is
/// available: the caller must then REFUSE to serve rather than fall back
/// to a predictable time/pid-derived token.
fn generate_serve_token() -> Option<String> {
    let mut buf = [0u8; 32];
    #[cfg(unix)]
    {
        use std::io::Read as _;
        let mut f = std::fs::File::open("/dev/urandom").ok()?;
        f.read_exact(&mut buf).ok()?;
    }
    #[cfg(not(unix))]
    {
        return None;
    }
    Some(buf.iter().fold(String::new(), |mut acc, b| {
        use std::fmt::Write as _;
        write!(acc, "{:02x}", b).unwrap();
        acc
    }))
}

fn run_serve(cli: &Cli) -> i32 {
    // Stage 1.2: a token is always required in serve mode. Resolve it
    // BEFORE binding or announcing anything: if the operator did not
    // supply one and the OS CSPRNG is unavailable, refuse to start —
    // a predictable token would be worse than no server. The token is
    // compared case-sensitively (it is NOT lowercased anywhere).
    let (serve_token, token_generated) = match cli.serve_token.as_deref() {
        Some(t) if !t.trim().is_empty() => (t.to_string(), false),
        _ => match generate_serve_token() {
            Some(t) => (t, true),
            None => {
                eprintln!("error: no --serve-token given and OS randomness (/dev/urandom) is unavailable; refusing to start serve with a predictable token. Pass --serve-token explicitly.");
                return 1;
            }
        },
    };
    let addr = format!("{}:{}", cli.host, cli.port);
    let listener = match std::net::TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error binding {}: {}", addr, e);
            return 1;
        }
    };
    // Actual bound port (matters when --port 0 lets the OS choose):
    // Host-header validation must use the port clients really reach.
    let bound = match listener.local_addr() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error reading bound address: {}", e);
            return 1;
        }
    };
    let bound_port = bound.port();
    eprintln!(
        "termagent serve listening on http://{} (bound to {}; agents: GET /health, GET /fetch?url=...&format=json; threaded, one connection per thread)",
        bound, cli.host
    );
    if token_generated {
        eprintln!(
            "serve token: no --serve-token given; generated a random one: {} (pass it as Authorization: Bearer <token> or X-Termagent-Token: <token>)",
            serve_token
        );
    }
    let is_local = matches!(cli.host.as_str(), "127.0.0.1" | "localhost" | "::1");
    if !is_local {
        eprintln!(
            "warning: binding {} exposes the fetch proxy to the network; ensure the serve token is secret and consider a firewall/reverse proxy.",
            cli.host
        );
    }
    let mut base_params = cli.params.clone();
    base_params.serve_token = Some(serve_token);
    // Stage 1.3: block loopback/private/link-local/ULA/unspecified by
    // default in serve mode; --serve-allow-private opts back in.
    if !cli.serve_allow_private {
        base_params.block_non_public = true;
    }
    let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        // Atomic reservation (CAS): increment only below the cap; on
        // contention retry with the fresh value — no load-then-add race.
        let reserved = loop {
            let n = active.load(std::sync::atomic::Ordering::SeqCst);
            if n >= 64 {
                break false;
            }
            match active.compare_exchange(
                n,
                n + 1,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            ) {
                Ok(_) => break true,
                Err(_) => continue,
            }
        };
        if !reserved {
            let _ = stream.write_all(
                http_response(503, "application/json", "{\"error\":\"too busy\"}").as_bytes(),
            );
            continue;
        }
        let bp = base_params.clone();
        let counter = active.clone();
        let bh = cli.host.clone();
        std::thread::spawn(move || {
            // RAII: the slot is released when the guard drops — including
            // on panic unwind — never by a manual decrement that a dead
            // thread could skip.
            let _guard = ConnGuard(counter);
            handle_client(stream, bp, bh.as_str(), bound_port);
        });
    }
    0
}

// ---------------------------------------------------------------- texts

const SHORT_HELP: &str = "termagent — terminal browser for AI agents. Try: termagent fetch <url> --json --max-tokens 2000 | termagent view <url> (TUI) | termagent search <words> --open 1 | termagent source <words> --top 3 | termagent cheatsheet | termagent repl";

const HELP: &str = "termagent — a from-scratch terminal browser built only for AI agents

No Chromium/WebKit rendering engine, no JavaScript. Pages are fetched,
parsed by termagent's own HTML parser, reduced to compact semantic
markdown, and handed to the agent in budgeted chunks.

Usage:
  termagent fetch <url> [options]        fetch + extract one page
  termagent view <url>                   full-screen terminal TUI browser
  termagent parse <file.html|->          extract a local file (offline)
  termagent paste [file.html] [--clipboard]  extract pasted HTML/text from stdin (no fetch)
  termagent repl [url]                   scripted interactive session
  termagent crawl <url> --depth 1        site map as JSONL (parallel)
  termagent search <words> [--open N]    web search, min-token results [--engine auto|ddg|bing|marginalia] [--page N]
  termagent source <words> [--top N]     sourcing agent: top hits opened in parallel, excerpts under one token budget
  termagent bench <url-or-file...>       measure ms + tokens saved
  termagent serve --port 8787 [--serve-token T] [--serve-allow-private]
                                           local HTTP API for agents (Bearer auth; non-public IPs blocked)
  termagent cheatsheet                   one-page agent learn card

Fetch options:
  --json | --md | --text                  output format (auto: json when piped)
  --max-tokens N                          stop after ~N tokens (chunk-aligned)
  --chunk K --chunk-size 1000             fetch only chunk K of the page
  --query STR                             excerpts around matches only
  --section HEADING                       section under a heading (repeatable: --section A --section B, one fetch)
  --tables-only                           only table lines
  --diff                                  only lines changed since last fetch
  --outline-only | --links-only           headings, or link table, only
  --structured-only                       JSON-LD structured records only
  --tables-json                           tables as JSON arrays (typed data)
  --compact                               single-line JSON (fewest tokens)
  --min | --full-json                     min wire format (default when piped) | readable JSON schema
  --no-links                              drop [L#] refs + link table (pure-text reading)
  --click L3                              follow link ref from this page
  --fill C1=value --submit C2             fill + submit a form
  --jar NAME                              named cookie session jar (persisted login flows; REPL: jar/login/logout)
  --full                                  render nav/footer too (default: main only)
  --stdin | --clipboard                   read page source from stdin/clipboard instead of fetching
  --no-cache --ignore-robots --timeout S --max-bytes N
  --inline-links / --no-inline-links      full URLs inline vs [L#] refs (default: refs)
  --depth N --max-pages N                 crawl options (--any-host; --filter GLOB repeatable; frontier = same-domain + --query hits first)

JSON output fields: schema, url, final_url, status, redirects, title,
est_tokens, full_est_tokens, raw_est_tokens, saved_pct, ms, from_cache,
chunks, outline[], links[{id,text,url}], controls[{id,kind,name,label,
value,checked,options,method,action,form}], content (null for links-only), structured (JSON-LD records when present), tables_data (when tables exist).
Link refs look like [L12]; control refs like C3 (see controls[]).

Examples:
  termagent fetch https://example.com --json --outline-only
  termagent fetch https://example.com --json --max-tokens 1500
  termagent fetch https://example.com --json --chunk 2
  termagent fetch https://example.com --json --section Benchmarks
  termagent fetch https://example.com --json --query price
  termagent fetch https://example.com --json --diff
  termagent fetch https://ex.com/form --json --fill C1=ada --submit C4
  termagent view https://example.com        # full-screen TUI (TTY only)
";

const CHEATSHEET: &str = r#"TERMAGENT CHEATSHEET (for AI agents — read this, ignore the web's usual browser advice)
You are using termagent, a text-only browser made for you. There is NO JavaScript, NO layout, NO pixels.
1) Recon cheaply first:  termagent fetch URL --json --outline-only      (headings only, ~100 tokens)
2) Read in budget:       termagent fetch URL --json --max-tokens 1500  (or --chunk 1,2,3...; see "chunks")
3) Or jump:              termagent fetch URL --json --query "price"    (excerpts only)
                          termagent fetch URL --json --section "Bench"   (repeat --section A --section B for several headings in ONE fetch; min format "ss":[[names],found])
                          termagent fetch URL --json --tables-only     (data tables only)
4) Re-check a page:      termagent fetch URL --json --diff             (only changed lines)
MIN FORMAT is the default whenever output is piped (and via the API): {"v":2,"f":final_url,"c":content,...} — single-letter keys, defaults omitted (st only if !=200; cf only if cached; rd only if >0; ch only if !=1; ft only if !=et; sp only if !=0; ti/de only if nonempty). k=kind code (f full,b budget,c chunk,q find,d diff,s section,t tables,o outline,l links). li=[[id,url]|[id,text,url]] with urls stripped of the shared "lb" prefix (prepend lb unless the url starts with http). co=[[id,kind,name,label,value,checked0/1,options,method,action,form,(enctype when multipart/json)]]. c has tables as TSV (header row first, no separator row). Force the readable schema with --full-json. --no-links removes [L#] markers and the li table for the cheapest pure-text reading. Errors always stay readable {"schema":1,"error":...}. Paste instead of fetching: printf '%s' "$HTML" | termagent paste --json --max-tokens 1500  (or termagent fetch --stdin --json; termagent paste --clipboard). JSON fields: title, outline[],
links[{id,text,url}], controls[{id,kind,name,label,value,...}], content (markdown; links are
[L#] refs, resolve ids in links[]), est_tokens, saved_pct, redirects.
Interact:  --click L3  follows a link.  --fill C1=value --submit C2  submits a form (GET/POST urlencoded, multipart, or JSON enctype). File inputs: --fill C2=@/path/to/file.
           --links-only lists the link table without page text. --full includes nav/footer.
Structured data: JSON-LD records ship in `structured` (full-json) / `sd` (min) when present; --structured-only dumps them alone, --tables-json emits tables as JSON arrays (also in `tables_data` full-json).
Sessions: --jar NAME selects a named cookie jar persisted across runs (REPL: jar NAME, login URL, fill+submit, logout, save-session NAME). Suspected JS shells (thin static text + heavy scripts, no embedded data) get a "possible JS-rendered page" hint instead of silent nav-only text.
Human TUI: termagent view URL   (j/k scroll, Tab+Enter links, / search, o open, q quit)
Scripted loop: termagent repl URL then: text | md | chunk 2 | find q | section X | tables | click L3 | fill C1 v | submit C2 | back
Many pages:        termagent crawl URL --depth 1 --max-pages 20 [--query TERM] [--filter GLOB]   (one compact JSON line per page incl. outline headings; frontier prioritizes same-domain and query hits)
Search:            termagent search words here [--max-results 5]   (min-token results; R1 = first hit; --engine bing|marginalia, --page 2 supported; auto falls back ddg-html→lite→bing→marginalia)
                   termagent search words here --open 1           (search + open hit 1 in one call)
Sourcing agent:    termagent source words here --top 3 --max-tokens 2000  (search + parallel-open top hits + query excerpts, one budget)
Local API:         termagent serve --port 8787 [--serve-token T]  then GET /fetch?url=...&format=json&max_tokens=1500, GET /crawl?url=...&depth=1&max_pages=20&filter=... (POST form or JSON body; token auth recommended before exposing)
Offline/test:      termagent parse file.html --json        termagent bench URL file.html
Rules: outputs are deterministic; refs (L#, C#) are stable for the same page+options.
Respect robots.txt by default (--ignore-robots overrides). Responses are cached with ETag revalidation.
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_detects_html_vs_text() {
        assert!(looks_like_html(
            "<!doctype html><html><body><p>hi</p></body></html>"
        ));
        assert!(looks_like_html("<div><p>a</p><p>b</p></div>"));
        assert!(!looks_like_html("# Title\n\nJust some *markdown* text."));
        assert!(!looks_like_html(""));
    }

    #[test]
    fn paste_markdown_source_page() {
        let params = FetchParams::default();
        let (res, page) = source_page(
            "# Title\n\nBody text.\n\n## Data\n\n| A | B |\n|---|---|\n| 1 | 2 |\n",
            "https://local.invalid/",
            &params,
            "paste",
        );
        assert_eq!(res.status, 200);
        assert!(page.markdown.contains("Body text."));
        assert_eq!(page.outline.len(), 2);
        assert_eq!(page.outline[0].text, "Title");
        assert_eq!(page.tables, 3);
    }

    #[test]
    fn min_tables_to_tsv() {
        let md = "# T\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n\ntext";
        let out = tables_to_tsv(md);
        assert!(out.contains("A\tB"), "out={:?}", out);
        assert!(out.contains("1\t2"), "out={:?}", out);
        assert!(!out.contains("---"), "out={:?}", out);
    }

    #[test]
    fn min_link_base() {
        let mk = |u: &str| extract::LinkRef {
            id: "L1".to_string(),
            text: u.to_string(),
            url: u.to_string(),
        };
        let links: Vec<extract::LinkRef> = [
            "https://example.com/a/1",
            "https://example.com/a/2",
            "https://example.com/a/3",
            "https://example.com/a/4",
        ]
        .iter()
        .map(|u| mk(u))
        .collect();
        assert_eq!(
            common_link_base(&links),
            Some("https://example.com/a/".to_string())
        );
        let mixed: Vec<extract::LinkRef> = ["https://a.com/x", "https://b.com/y"]
            .iter()
            .map(|u| mk(u))
            .collect();
        assert_eq!(common_link_base(&mixed), None);
    }

    #[test]
    fn min_json_shape() {
        let params = FetchParams {
            format: "json".into(),
            min: true,
            ..Default::default()
        };
        let (res, page) = source_page("<html><head><title>Tt</title></head><body><article><h1>Tt</h1><p>Body text</p><p><a href=\"https://example.com/x\">x</a></p></article></body></html>", "https://example.com/", &params, "https://example.com/");
        let out = render_output(&params, &res, &page, &[]).unwrap();
        assert!(out.starts_with("{\"v\":2"), "out={}", out);
        assert!(
            out.contains("\"li\":[[\"L1\",\"https://example.com/x\"]]"),
            "out={}",
            out
        );
        assert!(!out.contains("\"tool\""), "out={}", out);
    }

    #[test]
    fn strip_link_refs_works() {
        assert_eq!(strip_link_refs("see [L12] and x[L3]end"), "see and xend");
        assert_eq!(strip_link_refs("no refs here"), "no refs here");
        assert_eq!(strip_link_refs("[L1] start"), " start");
    }

    #[test]
    fn dominant_link_base() {
        let mk = |u: &str| extract::LinkRef {
            id: "L".to_string(),
            text: u.to_string(),
            url: u.to_string(),
        };
        let mut links: Vec<extract::LinkRef> = (0..6)
            .map(|i| mk(&format!("https://en.wikipedia.org/wiki/Page_{}", i)))
            .collect();
        links.push(mk("https://example.com/other"));
        assert_eq!(
            common_link_base(&links),
            Some("https://en.wikipedia.org/wiki/".to_string())
        );
    }

    #[test]
    fn paste_html_source_page_extracts() {
        let params = FetchParams::default();
        let (res, page) = source_page("<html><head><title>T</title></head><body><nav><a href=\"/x\">nav</a></nav><article><h1>Head</h1><p>Real content here.</p></article></body></html>", "https://example.com/", &params, "https://example.com/");
        assert_eq!(res.status, 200);
        assert!(page.markdown.contains("Real content here."));
    }
}

#[cfg(test)]
mod tests2 {
    use super::*;

    #[test]
    fn sitemap_locs_parse() {
        let xml = "<urlset><url><loc>https://ex.com/a</loc></url><url><loc>https://ex.com/b</loc></url></urlset>";
        let locs = sitemap_locs(xml).unwrap();
        assert_eq!(locs.len(), 2);
        assert_eq!(locs[1], "https://ex.com/b");
        assert!(sitemap_locs("<html>nope</html>").is_none());
    }

    #[test]
    fn status_bad_min_and_readable() {
        let p = FetchParams {
            format: "json".into(),
            ..Default::default()
        };
        assert!(output_status_bad("{\"v\":2,\"st\":404}", &p));
        assert!(!output_status_bad("{\"v\":2,\"f\":\"x\"}", &p));
        assert!(output_status_bad("{\"status\":500}", &p));
        assert!(!output_status_bad("{\"status\":200}", &p));
    }

    #[test]
    fn bench_file_path_detection() {
        assert!(looks_like_file_path("/tmp/nope.html"));
        assert!(looks_like_file_path("page.xml"));
        assert!(!looks_like_file_path("https://example.com/page.html"));
        assert!(!looks_like_file_path("https://example.com"));
    }
}

#[cfg(test)]
mod tests3 {
    use super::*;

    #[test]
    fn search_render_min_readable_text() {
        let results = vec![search::SearchResult {
            title: "Rust".into(),
            url: "https://rust-lang.org/".into(),
            snippet: "Rust site".into(),
        }];
        let mut p = FetchParams {
            format: "json".into(),
            ..Default::default()
        };
        let out = render_search(&p, "rust", &results);
        assert!(out.contains("\"k\":\"e\""), "out={}", out);
        assert!(
            out.contains("\"r\":[[\"Rust\",\"https://rust-lang.org/\",\"Rust site\"]]"),
            "out={}",
            out
        );
        p.full_json = true;
        let out2 = render_search(&p, "rust", &results);
        assert!(out2.contains("\"id\":\"R1\""), "out={}", out2);
        assert!(out2.contains("\"kind\":\"search\""), "out={}", out2);
        p.full_json = false;
        p.format = "text".into();
        let out3 = render_search(&p, "rust", &results);
        assert!(out3.contains("R1. Rust"), "out={}", out3);
    }
}

#[cfg(test)]
mod tests4 {
    use super::*;

    fn page(title: &str, url: &str, md: &str) -> SourcePage {
        SourcePage {
            title: title.into(),
            url: url.into(),
            markdown: md.into(),
        }
    }

    #[test]
    fn build_sources_respects_budget() {
        let filler = "word ".repeat(400); // ~500 tokens
        let pages = vec![
            page(
                "A",
                "https://a/",
                &format!("# A\n{} borrowing rocks {}", filler, filler),
            ),
            page(
                "B",
                "https://b/",
                &format!("# B\n{} more borrowing here {}", filler, filler),
            ),
            page("C", "https://c/", &format!("# C\n{}", filler)),
        ];
        let items = build_sources("borrowing", pages, 120);
        let total: usize = items.iter().map(|i| est_tokens(&i.content)).sum();
        assert!(total <= 120, "total={}", total);
        assert!(!items.is_empty());
        assert!(
            items[0].content.to_ascii_lowercase().contains("borrowing"),
            "c={}",
            items[0].content
        );
        assert!(
            !items[0].content.contains(">>"),
            "markers leaked: {}",
            items[0].content
        );
    }

    #[test]
    fn render_source_min_and_readable() {
        let items = vec![SourceItem {
            title: "T".into(),
            url: "https://x/".into(),
            content: "body".into(),
        }];
        let mut p = FetchParams {
            format: "json".into(),
            ..Default::default()
        };
        let out = render_source(&p, "q", &items, 1);
        assert!(out.contains("\"k\":\"u\""), "out={}", out);
        assert!(out.contains("\"x\":1"), "out={}", out);
        assert!(
            out.contains("\"s\":[[\"T\",\"https://x/\",\"body\"]]"),
            "out={}",
            out
        );
        p.full_json = true;
        let out2 = render_source(&p, "q", &items, 0);
        assert!(out2.contains("\"kind\":\"source\""), "out={}", out2);
        assert!(out2.contains("\"id\":\"S1\""), "out={}", out2);
    }
}

#[cfg(test)]
mod tests5 {
    use super::*;

    #[test]
    fn multipart_body_shape() {
        let parts = vec![
            FormPart::Text("title".into(), "hello".into()),
            FormPart::File(
                "doc".into(),
                "up.txt".into(),
                "text/plain".into(),
                b"file-body".to_vec(),
            ),
        ];
        let body = build_multipart(&parts, "----termagentX");
        let s = String::from_utf8_lossy(&body);
        assert!(
            s.contains("name=\"title\"\r\n\r\nhello\r\n"),
            "body={:?}",
            s
        );
        assert!(s.contains("filename=\"up.txt\""), "body={:?}", s);
        assert!(s.contains("Content-Type: text/plain"), "body={:?}", s);
        assert!(
            s.ends_with("file-body\r\n------termagentX--\r\n"),
            "body={:?}",
            s
        );
    }

    #[test]
    fn est_tokens_calibration_shape() {
        assert_eq!(est_tokens(""), 0);
        let ascii = est_tokens("hello world this is a plain english sentence for testing");
        assert!((8..=16).contains(&ascii), "ascii={}", ascii);
        let cjk = est_tokens("机器学习是人工智能的一个分支，它研究如何让计算机从数据中学习");
        assert!(cjk >= 28, "cjk={} (expect ~1 tok/char)", cjk);
    }
}

#[cfg(test)]
mod tests6 {
    use super::*;

    #[test]
    fn source_dedupe_repeated_paragraph() {
        let para = "This crate provides an attribute macro for deriving traits automatically.";
        let md = format!("# T\n{}\n{} middle unique words here\n{}", para, para, para);
        let pages = vec![SourcePage {
            title: "A".into(),
            url: "https://a/".into(),
            markdown: md,
        }];
        let items = build_sources("attribute macro", pages, 800);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].content.lines().filter(|l| *l == para).count(), 1);
    }

    #[test]
    fn paste_final_url_is_honest() {
        let params = FetchParams::default();
        let (res, _) = source_page(
            "# Hi\n\nbody text here",
            "https://local.invalid/",
            &params,
            "paste",
        );
        assert_eq!(res.final_url, "paste");
        let (res2, _) = source_page(
            "<html><body><p>x</p></body></html>",
            "https://ex.com/",
            &params,
            "https://ex.com/",
        );
        assert_eq!(res2.final_url, "https://ex.com/");
    }
}

#[cfg(test)]
mod tests7 {
    use super::*;

    #[test]
    fn serve_token_check() {
        assert!(serve_token_ok("bearer s3cret", "", "s3cret"));
        assert!(serve_token_ok("", "s3cret", "s3cret"));
        assert!(serve_token_ok("bearer s3cret", "anything", "s3cret"));
        assert!(!serve_token_ok("bearer wrong", "", "s3cret"));
        assert!(!serve_token_ok("", "", "s3cret"));
        assert!(!serve_token_ok("bearer ", "", "s3cret"));
        assert!(!serve_token_ok("basic c3czcmV0", "", "s3cret"));
    }
}

#[cfg(test)]
mod tests9 {
    use super::*;

    #[test]
    fn structured_and_tables_json_render() {
        let html = "<html><head><title>T</title><script type=\"application/ld+json\">{\"@type\":\"Article\",\"headline\":\"Hi There\"}</script></head><body><main><p>some body text for the page</p><table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table></main></body></html>";
        let mut params = FetchParams {
            format: "json".into(),
            full_json: true,
            ..Default::default()
        };
        let (res, page) = source_page(html, "https://ex.com/", &params, "https://ex.com/");
        assert!(
            page.structured.contains("\"headline\":\"Hi There\""),
            "sd={}",
            page.structured
        );
        let out = render_output(&params, &res, &page, &[]).unwrap();
        assert!(out.contains("\"structured\":["), "out={}", out);
        assert!(
            out.contains("\"tables_data\":[[[\"A\",\"B\"],[\"1\",\"2\"]]]"),
            "out={}",
            out
        );
        // min format carries sd
        let pmin = FetchParams {
            format: "json".into(),
            min: true,
            ..Default::default()
        };
        let omin = render_output(&pmin, &res, &page, &[]).unwrap();
        assert!(omin.contains("\"sd\":["), "out={}", omin);
        // --tables-json: kind tables, content is the JSON arrays
        params.tables_json = true;
        let out2 = render_output(&params, &res, &page, &[]).unwrap();
        assert!(out2.contains("\"kind\":\"tables\""), "out={}", out2);
        assert!(
            out2.contains("[[[") && out2.contains("\\\"A\\\""),
            "out={}",
            out2
        );
        // --structured-only
        params.tables_json = false;
        params.structured_only = true;
        let out3 = render_output(&params, &res, &page, &[]).unwrap();
        assert!(out3.contains("\"kind\":\"structured\""), "out={}", out3);
        assert!(out3.contains("Hi There"), "out={}", out3);
    }
}

#[cfg(test)]
mod tests10 {
    use super::*;
    #[test]
    fn serve_json_strict_parse_and_forged_key_immunity() {
        // A "url" inside a nested object or a string value must not
        // shadow the real top-level member (parsed-key lookup).
        let mut q: HashMap<String, String> = HashMap::new();
        serve_json_into_query(
            r#"{"a":{"url":"inner"},"note":"see \"url\" here","url":"outer"}"#,
            &mut q,
        )
        .unwrap();
        assert_eq!(q.get("url").map(|s| s.as_str()), Some("outer"));
        // A nested-only "url" is NOT a top-level parameter.
        let mut q2: HashMap<String, String> = HashMap::new();
        serve_json_into_query(r#"{"a":{"url":"inner"}}"#, &mut q2).unwrap();
        assert!(!q2.contains_key("url"));
        // Invalid JSON is refused wholesale (caller answers 400) — no
        // substring fallback, no repeated/trailing commas, no trailing
        // garbage smuggling a second document.
        for bad in [
            r#"{"url":"x""#,          // truncated
            r#"{"url":"x"} garbage"#, // trailing content
            r#"{"url":"x",,}"#,       // repeated comma
            r#"{,"url":"x"}"#,        // leading comma
            r#"{"url":"x",}"#,        // trailing comma
            r#"{"url" "x"}"#,         // missing colon
            r#"[1,2]"#,               // non-object top level
            r#""just a string""#,
            "",
        ] {
            let mut qq: HashMap<String, String> = HashMap::new();
            assert!(
                serve_json_into_query(bad, &mut qq).is_err(),
                "must reject: {bad:?}"
            );
        }
        // Numbers, bools, numeric strings and the fills object merge.
        let mut q3: HashMap<String, String> = HashMap::new();
        serve_json_into_query(
            r#"{"url":"u1","max_tokens":42,"chunk":"7","full":true,"min":"1","fills":{"C1":"v1","C2":"v \"q\""}}"#,
            &mut q3,
        )
        .unwrap();
        assert_eq!(q3.get("url").map(|s| s.as_str()), Some("u1"));
        assert_eq!(q3.get("max_tokens").map(|s| s.as_str()), Some("42"));
        assert_eq!(q3.get("chunk").map(|s| s.as_str()), Some("7"));
        assert_eq!(q3.get("full").map(|s| s.as_str()), Some("true"));
        assert_eq!(q3.get("min").map(|s| s.as_str()), Some("1"));
        assert_eq!(q3.get("fill__C1").map(|s| s.as_str()), Some("v1"));
        assert_eq!(q3.get("fill__C2").map(|s| s.as_str()), Some("v \"q\""));
    }

    #[test]
    fn repl_line_reader_caps_and_drains() {
        let mut r: &[u8] = b"short line\nabcdefghij\nnext\n";
        assert_eq!(read_repl_line(&mut r, 5), Some(("short".to_string(), true)));
        // second over-cap line likewise truncated + drained
        assert_eq!(read_repl_line(&mut r, 5), Some(("abcde".to_string(), true)));
        assert_eq!(
            read_repl_line(&mut r, 5),
            Some(("next\n".to_string(), false))
        );
        assert_eq!(read_repl_line(&mut r, 5), None);

        let mut r: &[u8] = b"abcde\n";
        assert_eq!(
            read_repl_line(&mut r, 5),
            Some(("abcde\n".to_string(), false))
        );
        let mut r: &[u8] = b"eof-no-newline";
        assert_eq!(
            read_repl_line(&mut r, 100),
            Some(("eof-no-newline".to_string(), false))
        );
        let mut r: &[u8] = b"";
        assert_eq!(read_repl_line(&mut r, 5), None);
        // cap cutting a multibyte char: lossy replacement, truncated=true
        let mut r: &[u8] = "héllo\n".as_bytes();
        let (s, trunc) = read_repl_line(&mut r, 2).unwrap();
        assert!(
            trunc && s.starts_with('h') && s.contains('\u{fffd}'),
            "s={s:?}"
        );
    }

    #[test]
    fn nul_bytes_stripped_from_text() {
        let doc = crate::html::parse("<p>a\0b\0c</p>");
        assert_eq!(doc.subtree_text(0, 8), "abc");
    }
    #[test]
    fn serve_error_codes() {
        assert_eq!(serve_error_code("invalid URL: x"), 400);
        assert_eq!(
            serve_error_code("unsupported scheme 'ftp' (only http/https)"),
            400
        );
        assert_eq!(serve_error_code("missing url"), 400);
        assert_eq!(
            serve_error_code("bad request: chunk 9 out of range (page has 1 chunks)"),
            400
        );
        assert_eq!(serve_error_code("network error fetching x: timed out"), 502);
    }
    #[test]
    fn budget_zero_emits_nothing() {
        let params = FetchParams {
            max_tokens: Some(0),
            format: "json".to_string(),
            ..Default::default()
        };
        let page = Page {
            title: "T".to_string(),
            description: String::new(),
            markdown: "hello world this is plenty of content to chunk".to_string(),
            plain: String::new(),
            outline: Vec::new(),
            links: Vec::new(),
            controls: Vec::new(),
            main_tag: "body(fallback)".to_string(),
            dropped_dup_lines: 0,
            tables: 0,
            structured: String::new(),
            tables_data: Vec::new(),
        };
        let res = FetchResult {
            requested_url: "https://ex.com/".to_string(),
            final_url: "https://ex.com/".to_string(),
            status: 200,
            content_type: "text/html".to_string(),
            body: "<p>hello</p>".to_string(),
            body_bytes: b"<p>hello</p>".to_vec(),
            from_cache: false,
            elapsed_ms: 0,
            redirects: 0,
        };
        let out = render_output(&params, &res, &page, &[]).unwrap();
        assert!(
            out.contains("\"c\":\"\""),
            "zero budget must emit empty content: {}",
            out
        );
        assert!(
            !out.contains("hello world"),
            "zero budget leaked content: {}",
            out
        );
    }
    #[test]
    fn budget_mode_cjk_and_escape_overshoot() {
        // Regression: the old char-based cut (budget*4 chars) overshot the
        // token budget ~4x on CJK text, and the first-chunk exemption let
        // one oversized chunk through unbounded. The content payload must
        // now fit the budget in both md and (escaped) json modes.
        let md = "日本語のテキストですこれは予算テストです。".repeat(60);
        let page = Page {
            title: "T".to_string(),
            description: String::new(),
            markdown: md,
            plain: String::new(),
            outline: Vec::new(),
            links: Vec::new(),
            controls: Vec::new(),
            main_tag: "body(fallback)".to_string(),
            dropped_dup_lines: 0,
            tables: 0,
            structured: String::new(),
            tables_data: Vec::new(),
        };
        let res = FetchResult {
            requested_url: "https://ex.com/".to_string(),
            final_url: "https://ex.com/".to_string(),
            status: 200,
            content_type: "text/html".to_string(),
            body: "<p>x</p>".to_string(),
            body_bytes: b"<p>x</p>".to_vec(),
            from_cache: false,
            elapsed_ms: 0,
            redirects: 0,
        };
        for fmt in ["md", "json"] {
            let params = FetchParams {
                max_tokens: Some(80),
                format: fmt.to_string(),
                ..Default::default()
            };
            let out = render_output(&params, &res, &page, &[]).unwrap();
            // Extract the content payload (md: whole body; json: "c":"...").
            let content_est = if fmt == "json" {
                // The escaped content must itself fit: measure the raw
                // "c" payload by finding it between markers.
                let start = out.find("\"c\":\"").expect("json content field");
                let payload = &out[start + 5..];
                // payload runs to the closing quote before } — escaped
                // quotes inside are \" so the field ends at an unescaped ".
                let mut end = payload.len();
                let bytes = payload.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    if bytes[i] == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
                        end = i;
                        break;
                    }
                    i += 1;
                }
                est_tokens(&payload[..end])
            } else {
                est_tokens(&out)
            };
            assert!(
                content_est <= 80,
                "{} mode content est {} > budget 80 (out starts {:?})",
                fmt,
                content_est,
                &out[..out.len().min(120)]
            );
        }
        // fit_content_budget escape awareness direct check.
        let with_newlines = "line\n".repeat(200);
        let fitted = fit_content_budget(&with_newlines, 40, true);
        assert!(est_tokens(&json_str(&fitted)) <= 40);
    }
    #[test]
    fn plain_page_strips_controls() {
        let pg = plain_page("a\0b\x07c\td\ne\r\nf");
        assert_eq!(pg.markdown, "abc\td\ne\nf");
    }
    #[test]
    fn read_decoded_file_latin1() {
        let p = std::env::temp_dir().join(format!("ta-decode-test-{}.html", std::process::id()));
        std::fs::write(&p, b"<p>caf\xe9</p>").unwrap();
        let s = read_decoded_file(p.to_str().unwrap()).unwrap();
        assert!(s.contains("caf\u{e9}"), "got {:?}", s);
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(test)]
mod tests11 {
    use super::*;
    #[test]
    fn glob_match_cases() {
        assert!(glob_match("*.html", "http://ex.com/a/b.html"));
        assert!(glob_match(
            "http://ex.com/*rust*",
            "http://ex.com/rust/book"
        ));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "ac"));
        assert!(!glob_match("*.html", "http://ex.com/a.htm"));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("no-wild", "no-wild"));
        assert!(!glob_match("no-wild", "no-wildx"));
    }
    #[test]
    fn crawl_score_orders_domain_then_terms() {
        let terms = crawl_terms(&Some("rust ownership".to_string()));
        let seed = "https://ex.com";
        let best = crawl_link_score(
            "https://ex.com/rust-ownership",
            "Rust ownership guide",
            seed,
            1,
            &terms,
        );
        let same = crawl_link_score("https://ex.com/about", "About us", seed, 1, &terms);
        let cross = crawl_link_score(
            "https://other.com/rust-ownership",
            "Rust ownership",
            seed,
            1,
            &terms,
        );
        assert!(
            best > same && same > cross,
            "best={} same={} cross={}",
            best,
            same,
            cross
        );
        assert!(
            crawl_link_score("https://ex.com/a", "", seed, 1, &terms)
                > crawl_link_score("https://ex.com/a", "", seed, 3, &terms)
        );
    }
    #[test]
    fn script_stats_counts() {
        let html = "<script src=\"/js/main.js\"></script><script>var x=1;</script><p>hi</p><script>2</script>";
        let (n, content, ext) = script_stats(html);
        assert_eq!(n, 3);
        assert_eq!(ext, 1);
        assert!(content >= 9, "content={}", content);
        assert!(has_js_mount("<div id=\"root\"></div>"));
        assert!(!has_js_mount("<div id=\"content\"></div>"));
    }
    #[test]
    fn js_shell_hint_thresholds() {
        let page = Page {
            title: String::new(),
            description: String::new(),
            markdown: "tiny".to_string(),
            plain: "tiny".to_string(),
            outline: Vec::new(),
            links: Vec::new(),
            controls: Vec::new(),
            main_tag: "body(fallback)".to_string(),
            dropped_dup_lines: 0,
            tables: 0,
            structured: String::new(),
            tables_data: Vec::new(),
        };
        let mk = |body: &str| FetchResult {
            requested_url: "https://ex.com/".to_string(),
            final_url: "https://ex.com/".to_string(),
            status: 200,
            content_type: "text/html; charset=utf-8".to_string(),
            body: body.to_string(),
            body_bytes: body.as_bytes().to_vec(),
            from_cache: false,
            elapsed_ms: 0,
            redirects: 0,
        };
        let shell = mk("<html><body><div id=\"root\"></div><script src=\"/static/js/bundle.js\"></script></body></html>");
        assert!(js_shell_hint(&page, &shell).is_some());
        let plain_html = mk("<html><body><p>hi</p></body></html>");
        assert!(js_shell_hint(&page, &plain_html).is_none());
        let embedded = Page {
            main_tag: "embedded-data".to_string(),
            ..page.clone()
        };
        assert!(js_shell_hint(&embedded, &shell).is_none());
    }
}

#[cfg(test)]
mod stage1_security {
    use super::*;

    // ---- Stage 1.2: case-sensitive token comparison -------------------

    #[test]
    fn token_comparison_is_case_sensitive() {
        // "AbC" must NOT match expected "abc" (and vice versa).
        assert!(!serve_token_ok("Bearer abc", "", "AbC"));
        assert!(!serve_token_ok("Bearer AbC", "", "abc"));
        // Exact match works.
        assert!(serve_token_ok("Bearer AbC", "", "AbC"));
        assert!(serve_token_ok("Bearer abc", "", "abc"));
        // Wrong token rejected.
        assert!(!serve_token_ok("Bearer wrong", "", "AbC"));
        // X-Termagent-Token path, case-sensitive.
        assert!(serve_token_ok("", "AbC", "AbC"));
        assert!(!serve_token_ok("", "abc", "AbC"));
        // Empty token rejected.
        assert!(!serve_token_ok("Bearer ", "", "AbC"));
        assert!(!serve_token_ok("", "", "AbC"));
    }

    #[test]
    fn bearer_scheme_is_case_insensitive() {
        // RFC 7235: the scheme is case-insensitive; the value is not.
        assert!(serve_token_ok("bearer AbC", "", "AbC"));
        assert!(serve_token_ok("BEARER AbC", "", "AbC"));
        assert!(serve_token_ok("Bearer AbC", "", "AbC"));
    }

    // ---- Stage 1.2: Host header validation --------------------------

    #[test]
    fn host_header_matches_bound_address() {
        assert!(host_header_ok("127.0.0.1:8787", "127.0.0.1", 8787));
        assert!(
            host_header_ok("127.0.0.1:8787", "localhost", 8787),
            "loopback alias"
        );
        assert!(
            host_header_ok("localhost:8787", "127.0.0.1", 8787),
            "loopback alias"
        );
        assert!(host_header_ok("[::1]:8787", "::1", 8787));
        assert!(
            host_header_ok("[::1]:8787", "127.0.0.1", 8787),
            "loopback alias"
        );
    }

    #[test]
    fn host_header_rejects_foreign_host() {
        // Host-header injection / DNS-rebinding at the HTTP layer.
        assert!(!host_header_ok("evil.com:8787", "127.0.0.1", 8787));
        assert!(
            !host_header_ok("127.0.0.1:9999", "127.0.0.1", 8787),
            "wrong port"
        );
        assert!(!host_header_ok("", "127.0.0.1", 8787), "empty host");
        assert!(
            !host_header_ok("127.0.0.1", "127.0.0.1", 8787),
            "missing port"
        );
        // Non-loopback bound host: only the exact host:port is accepted.
        assert!(host_header_ok("203.0.113.5:8787", "203.0.113.5", 8787));
        assert!(
            !host_header_ok("127.0.0.1:8787", "203.0.113.5", 8787),
            "no loopback alias for public bind"
        );
    }

    #[test]
    fn split_host_port_handles_ipv6() {
        assert_eq!(
            split_host_port("127.0.0.1:8787"),
            ("127.0.0.1".to_string(), Some(8787))
        );
        assert_eq!(
            split_host_port("example.com"),
            ("example.com".to_string(), None)
        );
        assert_eq!(
            split_host_port("[::1]:8787"),
            ("::1".to_string(), Some(8787))
        );
        assert_eq!(split_host_port("[::1]"), ("::1".to_string(), None));
    }

    // ---- Stage 1.2: Origin validation --------------------------------

    #[test]
    fn origin_same_origin_allowed() {
        assert!(origin_ok("", "127.0.0.1:8787"), "no origin allowed");
        assert!(origin_ok("http://127.0.0.1:8787", "127.0.0.1:8787"));
        assert!(origin_ok("http://127.0.0.1:8787/", "127.0.0.1:8787"));
    }

    #[test]
    fn origin_cross_site_rejected() {
        assert!(!origin_ok("http://evil.com:8787", "127.0.0.1:8787"));
        assert!(
            !origin_ok("https://127.0.0.1:8787", "127.0.0.1:8787"),
            "different scheme is cross-origin"
        );
        assert!(
            !origin_ok("http://127.0.0.1:9999", "127.0.0.1:8787"),
            "different port is cross-origin"
        );
        assert!(!origin_ok("not-a-url", "127.0.0.1:8787"));
    }

    // ---- Stage 1.1: @-prefixed fill rejection (serve routes) --------

    #[test]
    fn serve_fill_at_prefix_rejected() {
        // params_from_query is the single entry point for all serve routes
        // (GET query, POST form, JSON body). A fill value starting with '@'
        // must be rejected.
        let base = FetchParams::default();
        let mut q = HashMap::new();
        q.insert("fill".to_string(), "C1:@/etc/passwd".to_string());
        let err = params_from_query(&base, &q).unwrap_err();
        assert!(
            err.contains("@") || err.contains("local file"),
            "err: {}",
            err
        );

        // JSON-body fills (fill__<ref>) are also rejected.
        let mut q2 = HashMap::new();
        q2.insert("fill__C1".to_string(), "@/etc/passwd".to_string());
        let err2 = params_from_query(&base, &q2).unwrap_err();
        assert!(
            err2.contains("@") || err2.contains("local file"),
            "err: {}",
            err2
        );
    }

    #[test]
    fn serve_fill_normal_value_allowed() {
        // A normal (non-@) fill value is still accepted.
        let base = FetchParams::default();
        let mut q = HashMap::new();
        q.insert("fill".to_string(), "C1:hello".to_string());
        let p = params_from_query(&base, &q).unwrap();
        assert_eq!(p.fills.len(), 1);
        assert_eq!(p.fills[0], ("C1".to_string(), "hello".to_string()));
    }

    // ---- Stage 1.3: token generation -------------------------------

    #[test]
    #[cfg(unix)]
    fn generated_token_is_nonempty_hex() {
        // OS-CSPRNG backed; None (refuse to serve) only when unavailable.
        let t = generate_serve_token().expect("unix /dev/urandom");
        assert_eq!(t.len(), 64, "256-bit hex token");
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()), "hex only: {}", t);
        // Two generations differ (randomness).
        let t2 = generate_serve_token().expect("unix /dev/urandom");
        assert_ne!(t, t2);
    }
}

#[cfg(test)]
mod serve_live_tests {
    use super::*;

    /// Serve one raw HTTP request through the real `handle_client` on a
    /// loopback socket and return the raw response. `{PORT}` in the
    /// template is replaced with the actual bound port (as a Host header
    /// would need). `half_close` shuts down the write side after sending
    /// (for short-body tests).
    fn serve_roundtrip(template: &str, token: &str, half_close: bool) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let raw = template.replace("{PORT}", &port.to_string());
        let params = FetchParams {
            serve_token: Some(token.to_string()),
            block_non_public: true,
            ..Default::default()
        };
        let host = "127.0.0.1".to_string();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_client(stream, params, &host, port);
        });
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        client.write_all(raw.as_bytes()).unwrap();
        if half_close {
            let _ = client.shutdown(std::net::Shutdown::Write);
        }
        let mut resp = String::new();
        let _ = client.read_to_string(&mut resp);
        let _ = server.join();
        resp
    }

    fn health_req(extra_headers: &str) -> String {
        format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{{PORT}}\r\n{extra_headers}\r\n")
    }

    #[test]
    fn serve_token_value_casing_preserved_end_to_end() {
        // Unit level: scheme case-insensitive, value case-sensitive.
        assert!(serve_token_ok("BEARER AbC-Tok", "", "AbC-Tok"));
        assert!(serve_token_ok("bearer AbC-Tok", "", "AbC-Tok"));
        assert!(!serve_token_ok("bearer abc-tok", "", "AbC-Tok"));
        assert!(!serve_token_ok("", "abc-tok", "AbC-Tok"));
        assert!(serve_token_ok("", "AbC-Tok", "AbC-Tok"));
        // End to end over a socket: header VALUES keep their casing
        // (regression: whole-line lowercasing accepted wrong-case tokens).
        let ok = serve_roundtrip(
            &health_req("Authorization: Bearer AbC-Tok-123\r\n"),
            "AbC-Tok-123",
            false,
        );
        assert!(ok.starts_with("HTTP/1.1 200"), "exact-case token: {ok:.80}");
        let bad = serve_roundtrip(
            &health_req("Authorization: Bearer abc-tok-123\r\n"),
            "AbC-Tok-123",
            false,
        );
        assert!(
            bad.starts_with("HTTP/1.1 401 Unauthorized"),
            "wrong-case token must be 401: {bad:.80}"
        );
        // X- token header: NAME casing irrelevant, VALUE case-sensitive.
        let ok2 = serve_roundtrip(
            &health_req("X-TERMAGENT-TOKEN: AbC-Tok-123\r\n"),
            "AbC-Tok-123",
            false,
        );
        assert!(
            ok2.starts_with("HTTP/1.1 200"),
            "X- header exact: {ok2:.80}"
        );
        let bad2 = serve_roundtrip(
            &health_req("x-termagent-token: abc-tok-123\r\n"),
            "AbC-Tok-123",
            false,
        );
        assert!(
            bad2.starts_with("HTTP/1.1 401"),
            "X- wrong case: {bad2:.80}"
        );
    }

    #[test]
    fn serve_rejects_bad_content_length_chunked_and_short_bodies() {
        let tok = "tok123";
        // Conflicting duplicate Content-Length -> 400
        let r = serve_roundtrip(
            &format!(
                "POST /health HTTP/1.1\r\nHost: 127.0.0.1:{{PORT}}\r\nAuthorization: Bearer {tok}\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello"
            ),
            tok,
            false,
        );
        assert!(r.starts_with("HTTP/1.1 400"), "conflicting CL: {r:.80}");
        // Identical duplicate Content-Length is harmless -> 200
        let r = serve_roundtrip(
            &format!(
                "POST /health HTTP/1.1\r\nHost: 127.0.0.1:{{PORT}}\r\nAuthorization: Bearer {tok}\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello"
            ),
            tok,
            false,
        );
        assert!(r.starts_with("HTTP/1.1 200"), "identical CL dup: {r:.80}");
        // Unparsable Content-Length -> 400
        let r = serve_roundtrip(
            &format!(
                "POST /health HTTP/1.1\r\nHost: 127.0.0.1:{{PORT}}\r\nAuthorization: Bearer {tok}\r\nContent-Length: abc\r\n\r\n"
            ),
            tok,
            false,
        );
        assert!(r.starts_with("HTTP/1.1 400"), "garbage CL: {r:.80}");
        // Chunked request body -> 501 (never silently dropped)
        let r = serve_roundtrip(
            &format!(
                "POST /fetch HTTP/1.1\r\nHost: 127.0.0.1:{{PORT}}\r\nAuthorization: Bearer {tok}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
            ),
            tok,
            false,
        );
        assert!(
            r.starts_with("HTTP/1.1 501 Not Implemented"),
            "chunked: {r:.80}"
        );
        // Body shorter than Content-Length (EOF mid-body) -> 400, never a
        // zero-padded partial body processed as complete
        let r = serve_roundtrip(
            &format!(
                "POST /fetch HTTP/1.1\r\nHost: 127.0.0.1:{{PORT}}\r\nAuthorization: Bearer {tok}\r\nContent-Length: 100\r\n\r\nshort"
            ),
            tok,
            true,
        );
        assert!(r.starts_with("HTTP/1.1 400"), "short body: {r:.80}");
    }

    #[test]
    fn serve_json_body_strict_over_socket() {
        let tok = "tok123";
        // Invalid JSON -> 400 (no substring recovery)
        let body = "{\"url\":xxx}";
        let r = serve_roundtrip(
            &format!(
                "POST /fetch HTTP/1.1\r\nHost: 127.0.0.1:{{PORT}}\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            ),
            tok,
            false,
        );
        assert!(r.starts_with("HTTP/1.1 400"), "invalid JSON: {r:.120}");
        assert!(r.contains("invalid JSON body"), "resp: {r:.160}");
        // A forged "url" inside a string value is NOT a parameter: the
        // request has no top-level url and must fail as missing-url
        // rather than fetching the forged target.
        let body2 = r#"{"note":"\"url\":\"http://127.0.0.1:9/x\"","format":"json"}"#;
        let r = serve_roundtrip(
            &format!(
                "POST /fetch HTTP/1.1\r\nHost: 127.0.0.1:{{PORT}}\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body2.len(),
                body2
            ),
            tok,
            false,
        );
        assert!(r.starts_with("HTTP/1.1 400"), "forged key: {r:.120}");
        assert!(r.contains("missing url"), "resp: {r:.160}");
        assert!(!r.contains("127.0.0.1:9"), "forged target leaked: {r:.160}");
    }

    #[test]
    fn serve_origin_rejection_has_reason_phrase() {
        let r = serve_roundtrip(
            &health_req("Authorization: Bearer tok123\r\nOrigin: http://evil.example:9999\r\n"),
            "tok123",
            false,
        );
        assert!(
            r.starts_with("HTTP/1.1 403 Forbidden"),
            "cross-origin: {r:.80}"
        );
    }

    #[test]
    fn serve_params_clamped_and_fill_escapes() {
        let base = FetchParams::default();
        let mut q: HashMap<String, String> = HashMap::new();
        q.insert("timeout".into(), "99999".into());
        q.insert("max_bytes".into(), "999999999999".into());
        q.insert("chunk_size".into(), "999999999".into());
        let p = params_from_query(&base, &q).unwrap();
        assert_eq!(p.timeout, 300);
        assert_eq!(p.max_bytes, 32 * 1024 * 1024);
        assert_eq!(p.chunk_size, 100_000);
        // fill escapes: \, and \: are literal separators inside values
        let mut q2: HashMap<String, String> = HashMap::new();
        q2.insert("fill".into(), r"C1:a\,b\:c,C2:x\\y".to_string());
        let p2 = params_from_query(&base, &q2).unwrap();
        assert_eq!(
            p2.fills,
            vec![
                ("C1".to_string(), "a,b:c".to_string()),
                ("C2".to_string(), "x\\y".to_string()),
            ]
        );
    }
}
