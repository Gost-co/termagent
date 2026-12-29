# TermAgent benchmarks

Measured with `benchmarks/run_bench.py` (`termagent bench`: parse + extract,
internal timing; median of repeated runs). Numbers are from the machine
below — rerun the script on yours to compare (see “Repeat it”).

## Environment

| | |
|---|---|
| Date (UTC) | 2026-12-29 14:46 UTC |
| TermAgent | 1.11.0 (`target/release/termagent`) |
| Binary size | 3,547,840 bytes (stripped release build) |
| Platform | Linux-6.1.158+-x86_64-with-glibc2.36 |
| CPU | Intel(R) Xeon(R) Processor @ 2.60GHz (2 cores visible) |
| RAM | 3.8 GiB |
| Git commit | `48b76b5` |
| Token counting | termagent calibrated estimator |

## Local targets (offline, reproducible)

| Target | Bytes | Raw est. tok | Content est. tok | Saved | Median ms |
|---|---:|---:|---:|---:|---:|
| examples/testpage.html (shipped fixture) | 2,131 | 582 | 190 | 67% | 0.191 |
| generated synthetic page (seed 42, --synthetic-bytes 1000000) | 1,289,736 | 340,966 | 109,945 | 67% | 18.274 |
| hidden-text fixture | 2,820 | 765 | 118 | 84% | 0.148 |

Median of 7 runs of `termagent bench <file>` (file read included;
process startup excluded). Raw = whole HTML file; content = extracted markdown.

## Trafilatura comparison (exact BPE table unavailable in this run)

| Target | Raw HTML | TermAgent content | Content saved | Trafilatura text | Trafilatura saved | Trafilatura ms |
|---|---:|---:|---:|---:|---:|---:|
| examples/testpage.html (shipped fixture) | — | — |  | 679 chars |  | 2.44 |
| generated synthetic page (seed 42, --synthetic-bytes 1000000) | — | — |  | 600,737 chars |  | 189.05 |
| hidden-text fixture | — | — |  | 1,002 chars |  | 2.27 |

Trafilatura emits plain text with no links/structure (that link-stripping is
its main saving); TermAgent keeps headings/tables and `[L#]` refs in `links[]`.
Rows show `—` when tiktoken/Trafilatura are not installed.

## Hidden-text fixture

`benchmarks/fixtures/hidden.html` carries 28 hidden-text traps (hidden attr,
aria-hidden, display/visibility/opacity/font-size/transparent/off-screen/clipped
inline styles, utility classes, stylesheet rules, hidden table cell/row,
hidden span in `<pre>`, closed `<details>`, hidden heading/link/form).
Extraction (default and `--full`) contains none of the SECRET markers: PASS.

## Live targets (network)

Skipped in the run that produced this file (no egress to those hosts from
the measurement sandbox). The script attempts them by default and reports
real numbers wherever the network allows:

- `https://example.com/` — bench https://example.com/ failed: https://example.com/: error network error fetching https://example.com/: tls connection init failed
- `https://www.rust-lang.org/` — bench https://www.rust-lang.org/ failed: https://www.rust-lang.org/: error network error fetching https://www.rust-lang.org/: tls connection init failed
- `https://en.wikipedia.org/wiki/Rust_(programming_language)` — bench https://en.wikipedia.org/wiki/Rust_(programming_language) failed: https://en.wikipedia.org/wiki/Rust_(programming_language): error network error fetching 

## Repeat it

```bash
cargo build --release
python3 benchmarks/run_bench.py --out BENCHMARKS.md          # local + live (best effort)
python3 benchmarks/run_bench.py --no-live --repeat 11        # offline only, tighter medians
pip install tiktoken trafilatura   # optional: exact BPE counts + Trafilatura comparison
TERMAGENT_BIN=/path/to/termagent python3 benchmarks/run_bench.py
```

Notes: the synthetic fixture is generated deterministically (seed 42).
`est_tokens` is TermAgent's calibrated estimator (~±15% vs cl100k_base);
install tiktoken for exact counts. Live timings are network-bound and will
vary; local medians should reproduce within noise on comparable hardware.
