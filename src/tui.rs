//! Full-screen terminal UI for humans (`termagent view <url>`).
//!
//! Written from scratch on raw ANSI escape sequences + termios raw mode
//! (via libc). No TUI framework: a single alternate-screen frame is drawn
//! per keypress — header bar, wrapped content viewport, status footer —
//! with link refs highlighted and cyclable, incremental search, session
//! history, and a help overlay. When stdin/stdout is not a TTY (agents,
//! pipes), this falls back to plain markdown output, so scripting is
//! never disturbed.

use crate::extract::LinkRef;
use crate::fetch::{FetchResult, Request};
use crate::{load_any, refs_in_text, FetchParams, Page};
use std::io::{IsTerminal, Read, Write};

pub fn run(params: &FetchParams) -> i32 {
    let agent = crate::fetch::make_agent(params.timeout);
    match run_with_agent(&agent, params, &params.url, &[]) {
        Some(_) => 0,
        None => 1,
    }
}

pub fn run_with_agent(
    agent: &ureq::Agent,
    params: &FetchParams,
    start_url: &str,
    secrets: &[String],
) -> Option<(FetchResult, Page, String)> {
    // The TUI highlights [L#] refs, so links must be in ref form here.
    let mut owned_params = params.clone();
    owned_params.inline_links = false;
    owned_params.format = "md".to_string();

    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        // Piped/agent context: plain markdown, identical to `fetch --md`.
        return match load_any(agent, start_url, &owned_params, &Request::get()) {
            Ok((res, page, key)) => {
                if let Ok(out) =
                    crate::render_output_with_secrets(&owned_params, &res, &page, &[], secrets)
                {
                    print!("{}", out);
                }
                Some((res, page, key))
            }
            Err(e) => {
                eprintln!("error: {}", crate::redact_sensitive_text(&e, secrets));
                None
            }
        };
    }

    let _guard = RawGuard::new();
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[?1000h\x1b[?1006h"); // alternate screen, hide cursor, mouse on
    let _ = out.flush();

    let mut tui = Tui {
        agent,
        params: &owned_params,
        secrets,
        history: Vec::new(),
        hist_pos: 0,
        current: None,
        lines: vec![DLine {
            text: "(nothing loaded — press o to open a URL, ? for help)".to_string(),
            code: false,
        }],
        width: 0,
        scroll: 0,
        refs: Vec::new(),
        selected: 0,
        mode: Mode::Normal,
        input: String::new(),
        query: String::new(),
        matches: Vec::new(),
        match_pos: 0,
        status: String::new(),
        show_help: false,
        last_click: None,
        stats: String::new(),
    };
    tui.load(start_url, true);
    tui.run_loop(&mut out);

    let _ = out.write_all(b"\x1b[0m\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l"); // reset, mouse off, show cursor, leave alternate screen
    let _ = out.flush();
    tui.current.take()
}

// ---------------------------------------------------------------- raw mode

struct RawGuard {
    #[cfg(unix)]
    original: libc::termios,
    #[cfg(not(unix))]
    _private: (),
}

impl RawGuard {
    fn new() -> Option<Self> {
        #[cfg(unix)]
        {
            unsafe {
                let mut orig: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(libc::STDIN_FILENO, &mut orig) != 0 {
                    return None;
                }
                let mut raw = orig;
                libc::cfmakeraw(&mut raw);
                if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                    return None;
                }
                Some(RawGuard { original: orig })
            }
        }
        #[cfg(not(unix))]
        {
            Some(RawGuard { _private: () })
        }
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}

// ---------------------------------------------------------------- keyboard

#[derive(Debug, Clone, PartialEq)]
enum Key {
    Char(char),
    Enter,
    Esc,
    Backspace,
    Tab,
    BackTab,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    CtrlC,
    Mouse(u8, i32, i32, bool), // button, x, y, press
    Unknown,
}

fn read_byte() -> Option<u8> {
    let mut b = [0u8; 1];
    match std::io::stdin().read_exact(&mut b) {
        Ok(()) => Some(b[0]),
        Err(_) => None,
    }
}

#[cfg(unix)]
fn poll_readable(ms: i32) -> bool {
    unsafe {
        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        libc::poll(&mut pfd, 1, ms) > 0 && (pfd.revents & libc::POLLIN) != 0
    }
}

#[cfg(not(unix))]
fn poll_readable(_ms: i32) -> bool {
    true
}

fn read_escape() -> Key {
    if !poll_readable(25) {
        return Key::Esc; // lone Esc (no following bytes quickly)
    }
    let second = match read_byte() {
        Some(b) => b,
        None => return Key::Esc,
    };
    if second != b'[' && second != b'O' {
        return Key::Esc;
    }
    if !poll_readable(25) {
        return Key::Unknown;
    }
    let third = match read_byte() {
        Some(b) => b,
        None => return Key::Unknown,
    };
    if third == b'<' {
        return read_mouse_sgr();
    }
    match third {
        b'A' => Key::Up,
        b'B' => Key::Down,
        b'C' => Key::Right,
        b'D' => Key::Left,
        b'H' => Key::Home,
        b'F' => Key::End,
        b'Z' => Key::BackTab,
        b'5' => {
            let _ = read_byte();
            Key::PageUp
        }
        b'6' => {
            let _ = read_byte();
            Key::PageDown
        }
        b'1' | b'7' => {
            let _ = read_byte();
            Key::Home
        }
        b'4' | b'8' => {
            let _ = read_byte();
            Key::End
        }
        _ => Key::Unknown,
    }
}

fn read_mouse_sgr() -> Key {
    let mut buf = String::new();
    for _ in 0..16 {
        if !poll_readable(25) {
            break;
        }
        match read_byte() {
            Some(b'M') => return parse_mouse(&buf, true),
            Some(b'm') => return parse_mouse(&buf, false),
            Some(b) if b.is_ascii_digit() || b == b';' => buf.push(b as char),
            _ => break,
        }
    }
    Key::Unknown
}

fn parse_mouse(s: &str, press: bool) -> Key {
    let mut it = s.split(';');
    let b: i32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(-1);
    let x: i32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let y: i32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    if b < 0 {
        Key::Unknown
    } else {
        Key::Mouse(b as u8, x, y, press)
    }
}

fn read_key() -> Option<Key> {
    let b = read_byte()?;
    Some(match b {
        3 => Key::CtrlC,
        b'\r' | b'\n' => Key::Enter,
        127 | 8 => Key::Backspace,
        b'\t' => Key::Tab,
        27 => read_escape(),
        32..=126 => Key::Char(b as char),
        0xC0..=0xFF => {
            // UTF-8 multibyte char: read continuation bytes
            let need = if b >= 0xF0 {
                3
            } else if b >= 0xE0 {
                2
            } else {
                1
            };
            let mut bytes = vec![b];
            for _ in 0..need {
                if let Some(cb) = read_byte() {
                    bytes.push(cb);
                }
            }
            match std::str::from_utf8(&bytes)
                .ok()
                .and_then(|s| s.chars().next())
            {
                Some(c) => Key::Char(c),
                None => Key::Unknown,
            }
        }
        _ => Key::Unknown,
    })
}

// ---------------------------------------------------------------- layout

#[derive(Clone)]
struct DLine {
    text: String,
    code: bool,
}

fn disp_len(s: &str) -> usize {
    s.chars().count()
}

fn truncate_disp(s: &str, width: usize) -> String {
    if width == 0 || disp_len(s) <= width {
        return s.to_string();
    }
    if width <= 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(width - 1).collect();
    out.push('…');
    out
}

fn wrap_markdown(md: &str, width: usize) -> Vec<DLine> {
    let width = width.max(10);
    let mut out: Vec<DLine> = Vec::new();
    let mut in_fence = false;
    for line in md.lines() {
        if line.starts_with("```") {
            in_fence = !in_fence;
            out.push(DLine {
                text: truncate_disp(line, width),
                code: false,
            });
            continue;
        }
        if in_fence || line.starts_with('|') {
            out.push(DLine {
                text: truncate_disp(line, width),
                code: in_fence,
            });
            continue;
        }
        if line.trim().is_empty() {
            out.push(DLine {
                text: String::new(),
                code: false,
            });
            continue;
        }
        let indent_len = line.chars().take_while(|c| *c == ' ').count();
        let indent = " ".repeat(indent_len);
        let avail = width.saturating_sub(indent_len).max(8);
        // tokens (hard-splitting over-long words)
        let mut tokens: Vec<String> = Vec::new();
        for word in line.split_whitespace() {
            let mut rest = word;
            while rest.chars().count() > avail {
                let cut: String = rest.chars().take(avail).collect();
                tokens.push(cut);
                let byte_idx = rest
                    .char_indices()
                    .nth(avail)
                    .map(|(i, _)| i)
                    .unwrap_or(rest.len());
                rest = &rest[byte_idx..];
            }
            if !rest.is_empty() {
                tokens.push(rest.to_string());
            }
        }
        if tokens.is_empty() {
            out.push(DLine {
                text: String::new(),
                code: false,
            });
            continue;
        }
        let mut cur = indent.clone();
        let mut cur_len = indent_len;
        for tok in tokens {
            let tl = disp_len(&tok);
            if cur_len > indent_len && cur_len + 1 + tl > width {
                out.push(DLine {
                    text: cur.clone(),
                    code: false,
                });
                cur = indent.clone();
                cur_len = indent_len;
                cur.push_str(&tok);
                cur_len += tl;
            } else {
                if cur_len > indent_len {
                    cur.push(' ');
                    cur_len += 1;
                }
                cur.push_str(&tok);
                cur_len += tl;
            }
        }
        out.push(DLine {
            text: cur,
            code: false,
        });
    }
    if out.is_empty() {
        out.push(DLine {
            text: String::new(),
            code: false,
        });
    }
    out
}

const HELP_LINES: &[&str] = &[
    "TermAgent TUI — keyboard help",
    "",
    "j / k / Up / Down       scroll one line",
    "Space / PgDn            page down",
    "PgUp                    page up",
    "d / u                   half page down / up",
    "g / G                   top / bottom",
    "Tab / Shift-Tab         cycle links (highlighted [L#])",
    "Enter                   follow selected link",
    "b / Left                back        f / Right  forward",
    "r                       reload",
    "/                       search text (n / N = next / previous)",
    "o                       open URL",
    "?                       toggle this help",
    "mouse wheel           scroll",
    "click link            select (double-click follows)",
    "q / Esc / Ctrl-C        quit",
    "",
    "Content is extracted article text: main content only,",
    "no JavaScript, no layout, no images — built for reading fast.",
];

#[derive(PartialEq)]
enum Mode {
    Normal,
    Search,
    Open,
}

struct Tui<'a> {
    agent: &'a ureq::Agent,
    params: &'a FetchParams,
    secrets: &'a [String],
    history: Vec<String>,
    hist_pos: usize,
    current: Option<(FetchResult, Page, String)>,
    lines: Vec<DLine>,
    width: usize,
    scroll: usize,
    refs: Vec<LinkRef>,
    selected: usize,
    mode: Mode,
    input: String,
    query: String,
    matches: Vec<usize>,
    match_pos: usize,
    status: String,
    show_help: bool,
    last_click: Option<(usize, std::time::Instant)>,
    stats: String,
}

fn term_size() -> (usize, usize) {
    #[cfg(unix)]
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            return (ws.ws_col as usize, (ws.ws_row as usize).max(3));
        }
    }
    (80, 24)
}

impl Tui<'_> {
    fn viewport_rows(&self) -> usize {
        term_size().1.saturating_sub(2).max(1)
    }

    fn content_len(&self) -> usize {
        if self.show_help {
            HELP_LINES.len()
        } else {
            self.lines.len()
        }
    }

    fn max_scroll(&self) -> usize {
        self.content_len().saturating_sub(self.viewport_rows())
    }

    fn clamp_scroll(&mut self) {
        let m = self.max_scroll();
        if self.scroll > m {
            self.scroll = m;
        }
    }

    fn rewrap(&mut self, force: bool) {
        let (w, _) = term_size();
        if force || w != self.width {
            if let Some(cur) = self.current.as_ref() {
                self.width = w;
                let md = crate::redact_sensitive_text(&cur.1.markdown, self.secrets);
                self.lines = wrap_markdown(&md, w);
            }
        }
        if let Some(cur) = self.current.as_ref() {
            let page = &cur.1;
            self.refs = refs_in_text(&page.markdown, page);
            if self.selected >= self.refs.len() {
                self.selected = 0;
            }
        }
        self.clamp_scroll();
    }

    fn load(&mut self, url: &str, push: bool) -> bool {
        match load_any(self.agent, url, self.params, &Request::get()) {
            Ok((res, page, key)) => {
                if push {
                    self.history.truncate(self.hist_pos);
                    self.history.push(key.clone());
                    self.hist_pos = self.history.len();
                }
                let tok = crate::util::est_tokens(&page.markdown);
                let raw = crate::util::est_tokens(&res.body);
                let saved = if raw > tok && raw > 0 {
                    100 * (raw - tok) / raw
                } else {
                    0
                };
                self.stats = format!("~{} tok · -{}%", tok, saved);
                self.current = Some((res, page, key));
                self.scroll = 0;
                self.selected = 0;
                self.query.clear();
                self.matches.clear();
                self.match_pos = 0;
                self.show_help = false;
                self.rewrap(true);
                true
            }
            Err(e) => {
                self.status = format!("error: {}", e);
                false
            }
        }
    }

    fn find_matches(&mut self) {
        let q = self.query.to_ascii_lowercase();
        self.matches = if q.trim().is_empty() {
            Vec::new()
        } else {
            self.lines
                .iter()
                .enumerate()
                .filter(|(_, l)| crate::util::contains_ci_ascii(&l.text, &q))
                .map(|(i, _)| i)
                .collect()
        };
        self.match_pos = 0;
        if let Some(&first) = self.matches.first() {
            self.scroll = first;
        }
        self.clamp_scroll();
    }

    fn jump_match(&mut self, dir: i32) {
        if self.matches.is_empty() {
            self.status = "no matches for search".to_string();
            return;
        }
        let n = self.matches.len() as i32;
        self.match_pos = ((self.match_pos as i32 + dir).rem_euclid(n)) as usize;
        let line = self.matches[self.match_pos];
        let rows = self.viewport_rows();
        if line < self.scroll {
            self.scroll = line;
        } else if line >= self.scroll + rows {
            self.scroll = line + 1 - rows;
        }
    }

    fn select_link_on_line(&mut self, line_idx: usize) {
        if line_idx >= self.lines.len() {
            return;
        }
        let now = std::time::Instant::now();
        let again = self
            .last_click
            .map(|(l, tm)| l == line_idx && tm.elapsed() < std::time::Duration::from_millis(400))
            .unwrap_or(false);
        self.last_click = Some((line_idx, now));
        let found = self
            .refs
            .iter()
            .position(|l| self.lines[line_idx].text.contains(&format!("[{}]", l.id)));
        match found {
            Some(i) => {
                self.selected = i;
                if again {
                    let url = self.refs[i].url.clone();
                    self.load(&url, true);
                }
            }
            None => {
                self.status = "no link on that line".to_string();
            }
        }
    }

    fn cycle_link(&mut self, dir: i32) {
        if self.refs.is_empty() {
            self.status = "no links on this page".to_string();
            return;
        }
        let n = self.refs.len() as i32;
        self.selected = ((self.selected as i32 + dir).rem_euclid(n)) as usize;
        let id = self.refs[self.selected].id.clone();
        let needle = format!("[{}]", id);
        if let Some(li) = self.lines.iter().position(|l| l.text.contains(&needle)) {
            let rows = self.viewport_rows();
            if li < self.scroll {
                self.scroll = li;
            } else if li >= self.scroll + rows {
                self.scroll = li + 1 - rows;
            }
        }
        self.clamp_scroll();
    }

    fn back(&mut self) {
        if self.hist_pos > 1 {
            self.hist_pos -= 1;
            let u = self.history[self.hist_pos - 1].clone();
            self.load(&u, false);
        } else {
            self.status = "no back entry".to_string();
        }
    }

    fn forward(&mut self) {
        if self.hist_pos < self.history.len() {
            let u = self.history[self.hist_pos].clone();
            self.hist_pos += 1;
            self.load(&u, false);
        } else {
            self.status = "no forward entry".to_string();
        }
    }

    fn render_line(&self, line: &DLine, selected_id: &str, query_lower: &str) -> String {
        let is_match =
            !query_lower.is_empty() && crate::util::contains_ci_ascii(&line.text, query_lower);
        let base: &str = if is_match {
            "\x1b[1;33m"
        } else if line.code {
            "\x1b[36m"
        } else {
            ""
        };
        let mut out = String::new();
        out.push_str(base);
        let b = line.text.as_bytes();
        let mut start = 0usize;
        let mut i = 0usize;
        while i + 2 < b.len() {
            if b[i] == b'[' && b[i + 1] == b'L' {
                let mut j = i + 2;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j > i + 2 && j < b.len() && b[j] == b']' {
                    out.push_str(&line.text[start..i]);
                    let seg = &line.text[i..j + 1];
                    let id = &line.text[i + 1..j];
                    if id == selected_id {
                        out.push_str("\x1b[1;4;33m");
                    } else {
                        out.push_str("\x1b[2m");
                    }
                    out.push_str(seg);
                    out.push_str("\x1b[0m");
                    out.push_str(base);
                    start = j + 1;
                    i = j + 1;
                    continue;
                }
            }
            i += 1;
        }
        out.push_str(&line.text[start..]);
        if !base.is_empty() {
            out.push_str("\x1b[0m");
        }
        out
    }

    fn render(&mut self, out: &mut impl Write) {
        self.rewrap(false);
        let (w, h) = term_size();
        let rows = self.viewport_rows();
        let query_lower = self.query.to_ascii_lowercase();
        let selected_id: &str = self
            .refs
            .get(self.selected)
            .map(|r| r.id.as_str())
            .unwrap_or("");
        let mut frame = String::with_capacity(4096);

        // header (row 1, reversed)
        let header_text = match &self.current {
            Some((res, page, _)) => {
                let title = if page.title.is_empty() {
                    res.final_url.clone()
                } else {
                    page.title.clone()
                };
                format!("{}  —  {}", title, res.final_url)
            }
            None => "termagent".to_string(),
        };
        let header_text = crate::redact_sensitive_text(&header_text, self.secrets);
        frame.push_str(&format!("\x1b[1;1H\x1b[7m{}\x1b[0m", {
            let t = truncate_disp(&header_text, w);
            format!("{:<width$}", t, width = w)
        }));

        // content rows
        for r in 0..rows {
            let row_no = 2 + r;
            let idx = self.scroll + r;
            frame.push_str(&format!("\x1b[{};1H\x1b[2K", row_no));
            if self.show_help {
                if idx < HELP_LINES.len() {
                    frame.push_str(&truncate_disp(HELP_LINES[idx], w));
                }
            } else if idx < self.lines.len() {
                frame.push_str(&self.render_line(&self.lines[idx], selected_id, &query_lower));
            }
        }

        // footer (last row)
        let footer_text = match self.mode {
            Mode::Search => format!(" /{}_   (Enter jump · Esc cancel)", self.input),
            Mode::Open => format!(" Open: {}_   (Enter open · Esc cancel)", self.input),
            Mode::Normal => {
                if !self.status.is_empty() {
                    self.status.clone()
                } else if self.show_help {
                    " ? help · q quit ".to_string()
                } else {
                    let sel = match self.refs.get(self.selected) {
                        Some(l) => format!("{} <{}>", l.id, truncate_disp(&l.url, 40)),
                        None => "-".to_string(),
                    };
                    format!(
                        " {}/{} · links:{} sel:{} · {} · [Tab]link [Enter]follow [/]search [o]open [?]help [q]quit ",
                        if self.content_len() == 0 { 0 } else { self.scroll + 1 },
                        self.content_len(),
                        self.refs.len(),
                        sel,
                        self.stats
                    )
                }
            }
        };
        let footer_text = crate::redact_sensitive_text(&footer_text, self.secrets);
        frame.push_str(&format!(
            "\x1b[{};1H\x1b[2K\x1b[2m{}\x1b[0m",
            h,
            truncate_disp(&footer_text, w)
        ));

        let _ = out.write_all(frame.as_bytes());
        let _ = out.flush();
    }

    fn run_loop(&mut self, out: &mut impl Write) {
        loop {
            self.render(out);
            let key = match read_key() {
                Some(k) => k,
                None => break,
            };
            self.status.clear();
            let mut quit = false;

            match self.mode {
                Mode::Search | Mode::Open => match key {
                    Key::Enter => {
                        if self.mode == Mode::Search {
                            self.query = self.input.clone();
                            self.find_matches();
                            self.status =
                                format!("{} match(es) for {:?}", self.matches.len(), self.query);
                        } else {
                            let u = self.input.clone();
                            if !u.trim().is_empty() {
                                self.load(u.trim(), true);
                            }
                        }
                        self.mode = Mode::Normal;
                        self.input.clear();
                    }
                    Key::Esc | Key::CtrlC => {
                        self.mode = Mode::Normal;
                        self.input.clear();
                    }
                    Key::Backspace => {
                        self.input.pop();
                    }
                    Key::Char(c) => self.input.push(c),
                    _ => {}
                },
                Mode::Normal => match key {
                    Key::Char('q') | Key::CtrlC => quit = true,
                    Key::Esc => {
                        if self.show_help {
                            self.show_help = false;
                        } else {
                            quit = true;
                        }
                    }
                    Key::Char('j') | Key::Down => self.scroll += 1,
                    Key::Char('k') | Key::Up => self.scroll = self.scroll.saturating_sub(1),
                    Key::Char(' ') | Key::PageDown => self.scroll += self.viewport_rows(),
                    Key::PageUp => self.scroll = self.scroll.saturating_sub(self.viewport_rows()),
                    Key::Char('d') => self.scroll += (self.viewport_rows() / 2).max(1),
                    Key::Char('u') => {
                        self.scroll = self
                            .scroll
                            .saturating_sub((self.viewport_rows() / 2).max(1))
                    }
                    Key::Char('g') | Key::Home => self.scroll = 0,
                    Key::Char('G') | Key::End => self.scroll = usize::MAX / 2,
                    Key::Tab => self.cycle_link(1),
                    Key::BackTab => self.cycle_link(-1),
                    Key::Mouse(btn, _x, y, press) => {
                        if press {
                            if btn & 67 == 64 {
                                self.scroll = self.scroll.saturating_sub(3);
                            } else if btn & 67 == 65 {
                                self.scroll += 3;
                            } else if btn & 3 == 0 {
                                let row = self.scroll + (y as usize).saturating_sub(2);
                                self.select_link_on_line(row);
                            }
                        }
                    }
                    Key::Enter => {
                        if let Some(link) = self.refs.get(self.selected).cloned() {
                            let mut target = link.url.clone();
                            // Local-file page: links were resolved against the
                            // fake base; map them back to sibling files.
                            let cur_is_local = self
                                .current
                                .as_ref()
                                .map(|(_, _, k)| !k.contains("://"))
                                .unwrap_or(false);
                            if cur_is_local {
                                if let Some(rel) = target
                                    .strip_prefix("https://local.invalid")
                                    .map(|s| s.trim_start_matches('/').to_string())
                                {
                                    let cur_key = self.current.as_ref().unwrap().2.clone();
                                    if rel.is_empty() {
                                        target = cur_key;
                                    } else if let Some(parent) =
                                        std::path::Path::new(&cur_key).parent()
                                    {
                                        target = parent.join(&rel).to_string_lossy().into_owned();
                                    }
                                }
                            }
                            self.load(&target, true);
                        } else {
                            self.status = "no link selected (Tab to cycle links)".to_string();
                        }
                    }
                    Key::Char('b') | Key::Left => self.back(),
                    Key::Char('f') | Key::Right => self.forward(),
                    Key::Char('r') => {
                        if let Some((_, _, u)) = self.current.clone() {
                            self.load(&u, false);
                        }
                    }
                    Key::Char('/') => {
                        self.mode = Mode::Search;
                        self.input = self.query.clone();
                    }
                    Key::Char('n') => self.jump_match(1),
                    Key::Char('N') => self.jump_match(-1),
                    Key::Char('o') => {
                        self.mode = Mode::Open;
                        self.input = self
                            .current
                            .as_ref()
                            .map(|(_, _, u)| u.clone())
                            .unwrap_or_default();
                    }
                    Key::Char('?') => {
                        self.show_help = !self.show_help;
                        self.scroll = 0;
                    }
                    _ => {}
                },
            }
            self.clamp_scroll();
            if quit {
                break;
            }
        }
    }
}
