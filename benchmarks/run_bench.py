#!/usr/bin/env python3
"""Repeatable TermAgent benchmarks.

Measures, with `termagent bench` (parse + extract, internal timing):
  * token saving (raw HTML -> extracted content) on shipped and
    generated fixtures,
  * median wall time over repeated runs,
and, when the optional packages are available:
  * exact cl100k_base token counts via `tiktoken`
    (pip install tiktoken; first use downloads the BPE table),
  * a Trafilatura comparison (pip install trafilatura) on local files.

Live targets (example.com, rust-lang.org, Wikipedia) are attempted by
default and reported as skipped when the network is unavailable, so the
local numbers are reproducible fully offline.

Examples:
  cargo build --release
  python3 benchmarks/run_bench.py --out BENCHMARKS.md
  python3 benchmarks/run_bench.py --binary /path/to/termagent --repeat 11
  python3 benchmarks/run_bench.py --no-live --json results.json

The synthetic fixture is generated deterministically (seed 42) and the
hidden-text fixture (benchmarks/fixtures/hidden.html) doubles as a
correctness check: the run fails if any SECRET marker leaks into the
extracted output (normal or --full mode).
"""

import argparse
import json
import os
import platform
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
LIVE_URLS = [
    "https://example.com/",
    "https://www.rust-lang.org/",
    "https://en.wikipedia.org/wiki/Rust_(programming_language)",
]
WORDS = (
    "the quick brown fox jumps over a lazy dog while the parser quietly "
    "reduces a noisy document to its readable core for a token budget "
    "agent that reads headings tables lists and paragraphs only rust "
    "ownership lifetimes borrowing traits iterators closures modules "
    "crates cargo build test bench measure repeat median variance"
).split()


def find_binary(explicit):
    candidates = []
    if explicit:
        candidates.append(Path(explicit))
    if os.environ.get("TERMAGENT_BIN"):
        candidates.append(Path(os.environ["TERMAGENT_BIN"]))
    candidates += [REPO / "target" / "release" / "termagent", REPO / "termagent"]
    path_bin = shutil.which("termagent")
    if path_bin:
        candidates.append(Path(path_bin))
    for cand in candidates:
        if cand and cand.is_file():
            try:
                r = subprocess.run([str(cand), "--version"], capture_output=True, text=True, timeout=10)
                if r.returncode == 0 and "termagent" in r.stdout:
                    return cand, r.stdout.strip().split()[-1]
            except Exception:
                continue
    return None, None


def env_info(binary):
    info = {
        "date_utc": datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M UTC"),
        "platform": platform.platform(),
        "machine": platform.machine(),
        "cpu_count": os.cpu_count(),
        "python": platform.python_version(),
    }
    cpuinfo = Path("/proc/cpuinfo")
    if cpuinfo.exists():
        for line in cpuinfo.read_text(errors="replace").splitlines():
            if line.startswith("model name"):
                info["cpu"] = line.split(":", 1)[1].strip()
                break
    meminfo = Path("/proc/meminfo")
    if meminfo.exists():
        for line in meminfo.read_text(errors="replace").splitlines():
            if line.startswith("MemTotal:"):
                kb = int(line.split()[1])
                info["ram_gib"] = round(kb / 1024 / 1024, 1)
                break
    for tool in ("rustc", "cargo"):
        p = shutil.which(tool)
        if p:
            try:
                info[tool] = subprocess.run([p, "--version"], capture_output=True, text=True, timeout=10).stdout.strip()
            except Exception:
                pass
    git = shutil.which("git")
    if git:
        try:
            r = subprocess.run([git, "-C", str(REPO), "rev-parse", "--short", "HEAD"],
                               capture_output=True, text=True, timeout=10)
            if r.returncode == 0:
                info["git_commit"] = r.stdout.strip()
        except Exception:
            pass
    if binary:
        info["binary_bytes"] = binary.stat().st_size
    return info


def gen_synthetic(path, target_bytes, seed=42):
    """Deterministic ~target_bytes HTML page: chrome + article + hidden spam."""
    rng = random.Random(seed)

    def sentence(n=14):
        return " ".join(rng.choice(WORDS) for _ in range(n)).capitalize() + "."

    def para():
        return "<p>" + " ".join(sentence() for _ in range(rng.randint(3, 6))) + "</p>"

    css = "".join(f".cls{i}{{margin:{i%7}px;color:#333}}" for i in range(3000))
    parts = [
        "<!doctype html><html><head><title>Synthetic benchmark page</title>"
        f"<style>{css}.ghost{{display:none}}</style></head><body>",
        "<header><nav>" + "".join(f'<a href="/nav/{i}">nav link {i}</a> ' for i in range(300)) + "</nav></header>",
        "<aside>" + "".join(f"<p>Sidebar promo {i}: {sentence(24)}</p>" for i in range(40)) + "</aside>",
        "<main><article><h1>Synthetic benchmark article</h1>",
    ]
    size = sum(len(p) for p in parts)
    section = 0
    while size < target_bytes:
        section += 1
        chunk = [f"<h2>Section {section}</h2>"]
        chunk += [para() for _ in range(4)]
        chunk.append("<ul>" + "".join(f"<li>{sentence(6)}</li>" for _ in range(6)) + "</ul>")
        chunk.append("<blockquote>" + para() + "</blockquote>")
        if section % 5 == 0:
            rows = "".join(
                "<tr>" + "".join(f"<td>{rng.choice(WORDS)} {rng.randint(0, 999)}</td>" for _ in range(5)) + "</tr>"
                for _ in range(10)
            )
            chunk.append(f"<table><tr><th>A</th><th>B</th><th>C</th><th>D</th><th>E</th></tr>{rows}</table>")
        if section % 7 == 0:
            chunk.append("<pre>" + "\n".join(f"line {i}: {sentence(8)}" for i in range(20)) + "</pre>")
        # hidden keyword spam that extraction must drop
        chunk.append('<div style="display:none">' + " ".join(sentence(20) for _ in range(12)) + "</div>")
        chunk.append('<p class="ghost">' + " ".join(sentence(20) for _ in range(8)) + "</p>")
        # repeated boilerplate line (dedupe keeps at most two)
        chunk.append("<p>Subscribe to the daily roundup for only nine ninety nine per month.</p>")
        block = "\n".join(chunk)
        parts.append(block)
        size += len(block)
    parts.append(
        "</article></main>"
        "<footer>" + "".join(f"<p>Footer link farm {i}: {sentence(24)}</p>" for i in range(40)) + "</footer>"
        "<script>" + ("var trackingPixel = function() { return 42; };\n" * 6000) + "</script></body></html>"
    )
    path.write_text("".join(parts), encoding="utf-8")
    return path


def load_tiktoken():
    try:
        import tiktoken
        enc = tiktoken.get_encoding("cl100k_base")
        return enc
    except Exception:
        return None


def benches(binary, target, repeat):
    """Run `termagent bench <target>` repeat times; return (median_ms, row)."""
    runs = []
    row = None
    for _ in range(repeat):
        r = subprocess.run([str(binary), "bench", str(target)], capture_output=True, text=True, timeout=600)
        if r.returncode != 0:
            raise RuntimeError(f"bench {target} failed: {r.stderr.strip()[:200]}")
        lines = [ln for ln in r.stdout.splitlines() if ln.startswith("{")]
        if not lines:
            raise RuntimeError(f"bench {target}: no JSON output (stdout not piped?)")
        row = json.loads(lines[-1])
        runs.append(row["ms"])
    return statistics.median(runs), row


def parse_json(binary, target, extra=()):
    r = subprocess.run([str(binary), "parse", str(target), "--json", "--full-json", *extra],
                       capture_output=True, text=True, timeout=600)
    if r.returncode != 0:
        raise RuntimeError(f"parse {target} failed: {r.stderr.strip()[:200]}")
    return json.loads(r.stdout)


def trafilatura_extract(body):
    import trafilatura  # optional dependency
    return trafilatura.extract(body) or ""


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--binary", help="path to termagent binary (default: target/release, ./termagent, PATH)")
    ap.add_argument("--repeat", type=int, default=7, help="runs per local target (median reported)")
    ap.add_argument("--synthetic-bytes", type=int, default=1_000_000, help="generated fixture size")
    ap.add_argument("--no-live", action="store_true", help="skip network targets")
    ap.add_argument("--no-trafilatura", action="store_true", help="skip Trafilatura even if installed")
    ap.add_argument("--out", help="write markdown report to this path")
    ap.add_argument("--json", help="write raw results JSON to this path")
    args = ap.parse_args()

    binary, version = find_binary(args.binary)
    if binary is None:
        print("error: no runnable termagent binary found; build one first:\n"
              "  cargo build --release\n"
              "or pass --binary PATH", file=sys.stderr)
        return 2
    repeat = max(1, args.repeat)
    enc = load_tiktoken()
    results = {"binary": str(binary), "version": version, "repeat": repeat,
               "tiktoken": enc is not None, "targets": [], "live": [], "live_skipped": []}
    env = env_info(binary)
    results["env"] = env

    with tempfile.TemporaryDirectory(prefix="termagent-bench-") as td:
        tmp = Path(td)
        synth = gen_synthetic(tmp / "synthetic.html", args.synthetic_bytes)
        local_targets = [
            ("examples/testpage.html (shipped fixture)", REPO / "examples" / "testpage.html"),
            (f"generated synthetic page (seed 42, --synthetic-bytes {args.synthetic_bytes})", synth),
            ("hidden-text fixture", REPO / "benchmarks" / "fixtures" / "hidden.html"),
        ]
        for label, path in local_targets:
            body = path.read_text(encoding="utf-8", errors="replace")
            median_ms, row = benches(binary, path, repeat)
            entry = {
                "target": label,
                "bytes": len(body.encode("utf-8")),
                "raw_est_tokens": row["raw_est_tokens"],
                "content_est_tokens": row["content_est_tokens"],
                "saved_pct": row["saved_pct"],
                "median_ms": round(median_ms, 3),
            }
            try:
                pj = parse_json(binary, path)
                entry["content"] = pj.get("content") or ""
                entry["markdown_est_tokens"] = pj.get("est_tokens")
            except Exception:
                entry["content"] = ""
            if enc is not None:
                entry["bpe_raw"] = len(enc.encode(body))
                entry["bpe_content"] = len(enc.encode(entry["content"]))
            if not args.no_trafilatura:
                try:
                    import trafilatura  # noqa: F401
                    times = []
                    text = ""
                    for _ in range(max(1, min(repeat, 3))):
                        t0 = time.perf_counter()
                        text = trafilatura_extract(body)
                        times.append((time.perf_counter() - t0) * 1000)
                    entry["trafilatura_ms"] = round(statistics.median(times), 2)
                    entry["trafilatura_tokens"] = len(enc.encode(text)) if enc else None
                    entry["trafilatura_chars"] = len(text)
                except Exception:
                    pass
            results["targets"].append(entry)
            print(f"{label}: {entry['bytes']} B, saved {entry['saved_pct']}%, median {entry['median_ms']} ms", file=sys.stderr)

        # hidden-text correctness check (normal + --full)
        hidden_path = REPO / "benchmarks" / "fixtures" / "hidden.html"
        leak = None
        for extra in ((), ("--full",)):
            pj = parse_json(binary, hidden_path, extra)
            blob = json.dumps(pj)
            if "SECRET" in blob:
                leak = extra or ("(default)",)
                break
        results["hidden_fixture_leak"] = leak
        if leak:
            print(f"hidden-text fixture FAILED: SECRET leaked with {leak}", file=sys.stderr)
            return 1
        print("hidden-text fixture: OK (no SECRET leakage, default and --full)", file=sys.stderr)

        if not args.no_live:
            for url in LIVE_URLS:
                try:
                    median_ms, row = benches(binary, url, 1)
                    results["live"].append({
                        "url": url, "ms_incl_fetch": round(median_ms, 2),
                        "bytes": row["bytes"], "raw_est_tokens": row["raw_est_tokens"],
                        "content_est_tokens": row["content_est_tokens"], "saved_pct": row["saved_pct"],
                    })
                except Exception as e:
                    results["live_skipped"].append({"url": url, "error": str(e)[:160]})

    report = render_report(results)
    print(report)
    if args.out:
        Path(args.out).write_text(report, encoding="utf-8")
    if args.json:
        clean = json.loads(json.dumps(results))
        for t in clean["targets"]:
            t.pop("content", None)
        Path(args.json).write_text(json.dumps(clean, indent=2), encoding="utf-8")
    return 0


def render_report(r):
    env = r["env"]
    lines = []
    lines.append("# TermAgent benchmarks")
    lines.append("")
    lines.append("Measured with `benchmarks/run_bench.py` (`termagent bench`: parse + extract,")
    lines.append("internal timing; median of repeated runs). Numbers are from the machine")
    lines.append("below — rerun the script on yours to compare (see “Repeat it”).")
    lines.append("")
    lines.append("## Environment")
    lines.append("")
    lines.append("| | |")
    lines.append("|---|---|")
    lines.append(f"| Date (UTC) | {env.get('date_utc')} |")
    lines.append(f"| TermAgent | {r['version']} (`{r['binary']}`) |")
    if env.get("binary_bytes"):
        lines.append(f"| Binary size | {env['binary_bytes']:,} bytes (stripped release build) |")
    lines.append(f"| Platform | {env.get('platform')} |")
    if env.get("cpu"):
        lines.append(f"| CPU | {env['cpu']} ({env.get('cpu_count')} cores visible) |")
    if env.get("ram_gib"):
        lines.append(f"| RAM | {env.get('ram_gib')} GiB |")
    if env.get("git_commit"):
        lines.append(f"| Git commit | `{env['git_commit']}` |")
    if env.get("rustc"):
        lines.append(f"| rustc | `{env['rustc']}` |")
    lines.append(f"| Token counting | termagent calibrated estimator" + (" + exact cl100k_base (tiktoken) where shown" if r["tiktoken"] else "") + " |")
    lines.append("")
    lines.append("## Local targets (offline, reproducible)")
    lines.append("")
    lines.append("| Target | Bytes | Raw est. tok | Content est. tok | Saved | Median ms |")
    lines.append("|---|---:|---:|---:|---:|---:|")
    for t in r["targets"]:
        lines.append(f"| {t['target']} | {t['bytes']:,} | {t['raw_est_tokens']:,} | {t['content_est_tokens']:,} | {t['saved_pct']}% | {t['median_ms']} |")
    lines.append("")
    lines.append(f"Median of {r['repeat']} runs of `termagent bench <file>` (file read included;")
    lines.append("process startup excluded). Raw = whole HTML file; content = extracted markdown.")
    lines.append("")
    if r["tiktoken"] or any("trafilatura_ms" in t for t in r["targets"]):
        if r["tiktoken"]:
            lines.append("## Exact BPE counts (cl100k_base) and Trafilatura comparison")
        else:
            lines.append("## Trafilatura comparison (exact BPE table unavailable in this run)")
        lines.append("")
        lines.append("| Target | Raw HTML | TermAgent content | Content saved | Trafilatura text | Trafilatura saved | Trafilatura ms |")
        lines.append("|---|---:|---:|---:|---:|---:|---:|")
        for t in r["targets"]:
            def fmt(v):
                return f"{v:,}" if isinstance(v, int) else "—"
            saved = ""
            if t.get("bpe_raw") and t.get("bpe_content") is not None:
                saved = f"{100 * (t['bpe_raw'] - t['bpe_content']) // max(1, t['bpe_raw'])}%"
            tsaved = ""
            if t.get("bpe_raw") and t.get("trafilatura_tokens") is not None:
                tsaved = f"{100 * (t['bpe_raw'] - t['trafilatura_tokens']) // max(1, t['bpe_raw'])}%"
            traf = fmt(t.get('trafilatura_tokens'))
            if t.get('trafilatura_tokens') is None and t.get('trafilatura_chars') is not None:
                traf = f"{t['trafilatura_chars']:,} chars"
            lines.append(
                f"| {t['target']} | {fmt(t.get('bpe_raw'))} | {fmt(t.get('bpe_content'))} | {saved} "
                f"| {traf} | {tsaved} | {t.get('trafilatura_ms', '—')} |"
            )
        lines.append("")
        lines.append("Trafilatura emits plain text with no links/structure (that link-stripping is")
        lines.append("its main saving); TermAgent keeps headings/tables and `[L#]` refs in `links[]`.")
        lines.append("Rows show `—` when tiktoken/Trafilatura are not installed.")
        lines.append("")
    lines.append("## Hidden-text fixture")
    lines.append("")
    if r.get("hidden_fixture_leak"):
        lines.append(f"FAILED: SECRET markers leaked into extraction ({r['hidden_fixture_leak']}).")
    else:
        lines.append("`benchmarks/fixtures/hidden.html` carries 28 hidden-text traps (hidden attr,")
        lines.append("aria-hidden, display/visibility/opacity/font-size/transparent/off-screen/clipped")
        lines.append("inline styles, utility classes, stylesheet rules, hidden table cell/row,")
        lines.append("hidden span in `<pre>`, closed `<details>`, hidden heading/link/form).")
        lines.append("Extraction (default and `--full`) contains none of the SECRET markers: PASS.")
    lines.append("")
    lines.append("## Live targets (network)")
    lines.append("")
    if r["live"]:
        lines.append("Single `termagent bench <url>` run; ms includes the network fetch.")
        lines.append("")
        lines.append("| URL | Bytes | Raw est. tok | Content est. tok | Saved | ms (incl. fetch) |")
        lines.append("|---|---:|---:|---:|---:|---:|")
        for t in r["live"]:
            lines.append(f"| {t['url']} | {t['bytes']:,} | {t['raw_est_tokens']:,} | {t['content_est_tokens']:,} | {t['saved_pct']}% | {t['ms_incl_fetch']} |")
        lines.append("")
    elif r["live_skipped"]:
        lines.append("Skipped in the run that produced this file (no egress to those hosts from")
        lines.append("the measurement sandbox). The script attempts them by default and reports")
        lines.append("real numbers wherever the network allows:")
        lines.append("")
        for s in r["live_skipped"]:
            lines.append(f"- `{s['url']}` — {s['error']}")
        lines.append("")
    else:
        lines.append("Not attempted (`--no-live`).")
        lines.append("")
    lines.append("## Repeat it")
    lines.append("")
    lines.append("```bash")
    lines.append("cargo build --release")
    lines.append("python3 benchmarks/run_bench.py --out BENCHMARKS.md          # local + live (best effort)")
    lines.append("python3 benchmarks/run_bench.py --no-live --repeat 11        # offline only, tighter medians")
    lines.append("pip install tiktoken trafilatura   # optional: exact BPE counts + Trafilatura comparison")
    lines.append("TERMAGENT_BIN=/path/to/termagent python3 benchmarks/run_bench.py")
    lines.append("```")
    lines.append("")
    lines.append("Notes: the synthetic fixture is generated deterministically (seed 42).")
    lines.append("`est_tokens` is TermAgent's calibrated estimator (~±15% vs cl100k_base);")
    lines.append("install tiktoken for exact counts. Live timings are network-bound and will")
    lines.append("vary; local medians should reproduce within noise on comparable hardware.")
    lines.append("")
    return "\n".join(lines)


if __name__ == "__main__":
    sys.exit(main())
