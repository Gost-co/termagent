//! Scripted REPL (`termagent repl [url]`): a line-oriented session over
//! a fetched page (text/md/chunk/find/section/tables/click/fill/submit/
//! back), plus the capped line reader it shares with paste mode. Input
//! lines are hard-capped (`read_repl_line`) so an unbounded paste cannot
//! exhaust memory.

use super::{
    build_form_submission, build_sources, control_value_is_masked, fetch_page, gather_sources,
    read_clipboard, read_decoded_file, redact_sensitive_text, render_output_with_secrets,
    search_results, sensitive_submission_values, source_page, Cli, FetchParams,
};
use crate::html;
use crate::tui;
use crate::extract::{self, Page};
use crate::fetch::{self, default_cache_dir, FetchResult, Request};
use std::collections::HashMap;
use std::io::{BufReader, IsTerminal, Write};

// ---------------------------------------------------------------- repl

/// Read one REPL line with a hard byte cap. Returns None only on clean
/// EOF with no data. A line over `cap` bytes is truncated to `cap` and
/// the remainder of the line is drained (never buffered, never executed
/// as commands); the bool reports truncation. Lossy UTF-8: a multi-byte
/// char cut by the cap becomes U+FFFD instead of failing the line.
pub(crate) fn read_repl_line<R: std::io::BufRead>(
    reader: &mut R,
    cap: u64,
) -> Option<(String, bool)> {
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

pub(crate) fn run_repl(cli: &Cli) -> i32 {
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
    // A later reload can reflect a submitted password into the response
    // body even when the immediate POST response did not contain it. Keep
    // these values for the rest of the session so every render redacts them.
    let mut submitted_secrets: Vec<String> = Vec::new();

    let open = |agent: &ureq::Agent,
                url: &str,
                p: &FetchParams,
                secrets: &[String],
                current: &mut Option<(FetchResult, Page, String)>,
                history: &mut Vec<String>,
                hist_pos: &mut usize,
                push: bool| {
        match fetch_page(agent, url, p, &Request::get()) {
            Ok((res, page)) => {
                let render_p = p.clone();
                match render_output_with_secrets(&render_p, &res, &page, &[], secrets) {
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
                    Err(e) => println!("error: {}", redact_sensitive_text(&e, secrets)),
                }
            }
            Err(e) => println!("error: {}", redact_sensitive_text(&e, secrets)),
        }
    };

    if let Some(u) = cli.positional.first() {
        open(
            &agent,
            u,
            &params,
            &submitted_secrets,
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
                    let tt = redact_sensitive_text(pg.title.trim(), &submitted_secrets);
                    let tt = tt.trim();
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
                    open(&agent, &rest, &params, &submitted_secrets, &mut current, &mut history, &mut hist_pos, true);
                }
            }
            "jar" => {
                if rest.is_empty() {
                    println!("jar: {}", params.jar.as_deref().unwrap_or("default"));
                } else if rest == "none" || rest == "default" {
                    params.jar = None;
                    println!("jar: default");
                } else {
                    match fetch::validate_jar_name(&rest) {
                        Ok(()) => {
                            params.jar = Some(rest.to_string());
                            println!("jar: {} (cookies persist per host in this jar)", rest);
                        }
                        Err(e) => println!("error: {}", e),
                    }
                }
            }
            "save-session" => {
                if rest.is_empty() {
                    println!("usage: save-session <name>  (switches to a named cookie jar; cookies persist automatically)");
                } else {
                    match fetch::validate_jar_name(&rest) {
                        Ok(()) => {
                            params.jar = Some(rest.to_string());
                            println!("session jar: {} (cookies persist per host automatically; later fetches in this session use jar '{}')", rest, rest);
                        }
                        Err(e) => println!("error: {}", e),
                    }
                }
            }
            "login" => {
                if rest.is_empty() {
                    println!("usage: login <url>  (opens the page; then fill <C#> <value> + submit <C#>; cookies persist in jar '{}')", params.jar.as_deref().unwrap_or("default"));
                } else {
                    fills.clear();
                    open(&agent, &rest, &params, &submitted_secrets, &mut current, &mut history, &mut hist_pos, true);
                    println!("login flow: fill <C#> <value> then submit <C#> — session cookies persist in jar '{}'", params.jar.as_deref().unwrap_or("default"));
                }
            }
            "logout" => {
                let dir = params.cache_dir.clone().unwrap_or_else(default_cache_dir);
                let label = params.jar.as_deref().unwrap_or("default");
                match fetch::clear_jar(&dir, params.jar.as_deref()) {
                    Ok(true) => println!("logged out: jar '{}' cleared", label),
                    Ok(false) => println!("jar '{}' was already empty", label),
                    Err(e) => println!("error: {}", e),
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
                                    open(&agent, &u, &params, &submitted_secrets, &mut current, &mut history, &mut hist_pos, true);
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
                    open(&agent, &u, &params, &submitted_secrets, &mut current, &mut history, &mut hist_pos, false);
                } else {
                    println!("nothing open");
                }
            }
            "back" => {
                if hist_pos > 1 {
                    hist_pos -= 1;
                    let u = history[hist_pos - 1].clone();
                    open(&agent, &u, &params, &submitted_secrets, &mut current, &mut history, &mut hist_pos, false);
                } else {
                    println!("no back entry");
                }
            }
            "forward" => {
                if hist_pos < history.len() {
                    let u = history[hist_pos].clone();
                    hist_pos += 1;
                    open(&agent, &u, &params, &submitted_secrets, &mut current, &mut history, &mut hist_pos, false);
                } else {
                    println!("no forward entry");
                }
            }
            "text" | "md" | "json" | "outline" | "links" => {
                if let Some((res, page, _)) = &current {
                    let mut p = params.clone();
                    p.format = if cmd == "text" { "text".into() } else if cmd == "json" { "json".into() } else if cmd == "outline" { "outline".into() } else if cmd == "links" { "links".into() } else { "md".into() };
                    p.url = res.final_url.clone();
                    match render_output_with_secrets(&p, res, page, &[], &submitted_secrets) {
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
                        let id = redact_sensitive_text(&c.id, &submitted_secrets);
                        let name = redact_sensitive_text(&c.name, &submitted_secrets);
                        let label = redact_sensitive_text(&c.label, &submitted_secrets);
                        let value = if control_value_is_masked(c) {
                            "[hidden]".to_string()
                        } else {
                            redact_sensitive_text(&c.value, &submitted_secrets)
                        };
                        println!(
                            "{} [{}] name={} label={:?} value={:?} {}",
                            id,
                            c.kind,
                            name,
                            label,
                            value,
                            if c.checked { "checked" } else { "" }
                        );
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
                        match render_output_with_secrets(&p, res, page, &[], &submitted_secrets) {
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
                    match render_output_with_secrets(&p, res, page, &[], &submitted_secrets) {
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
                    match render_output_with_secrets(&params, &res, &page, &[], &submitted_secrets) {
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
                    match render_output_with_secrets(&p, res, page, &[], &submitted_secrets) {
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
                    match render_output_with_secrets(&p, res, page, &[], &submitted_secrets) {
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
                        if let Some((r2, p2, url2)) =
                            tui::run_with_agent(&agent, &params, &start, &submitted_secrets)
                        {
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
                        open(&agent, &link.url, &params, &submitted_secrets, &mut current, &mut history, &mut hist_pos, true);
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
                    for secret in sensitive_submission_values(&page, &fills) {
                        if !submitted_secrets.contains(&secret) {
                            submitted_secrets.push(secret);
                        }
                    }
                    match build_form_submission(&page, &res.final_url, rest.trim(), &fills) {
                        Ok((url2, req2)) => {
                            let _ = u;
                            match fetch_page(&agent, &url2, &params, &req2) {
                                Ok((r2, p2)) => {
                                    let rp = params.clone();
                                    match render_output_with_secrets(&rp, &r2, &p2, &[format!("submitted {}", rest.trim())], &submitted_secrets) {
                                        Ok(out) => print!("{}", out),
                                        Err(e) => println!(
                                            "error: {}",
                                            redact_sensitive_text(&e, &submitted_secrets)
                                        ),
                                    }
                                    history.truncate(hist_pos);
                                    history.push(url2.clone());
                                    hist_pos = history.len();
                                    current = Some((r2, p2, url2));
                                }
                                Err(e) => println!(
                                    "error: {}",
                                    redact_sensitive_text(&e, &submitted_secrets)
                                ),
                            }
                        }
                        Err(e) => println!(
                            "error: {}",
                            redact_sensitive_text(&e, &submitted_secrets)
                        ),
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
                match render_output_with_secrets(&params, &res, &page, &[], &submitted_secrets) {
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
