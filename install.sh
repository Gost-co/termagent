#!/bin/sh
# TermAgent installer: fetch the prebuilt binary for this platform from the
# latest GitHub Release (static musl build preferred on Linux), verify its
# SHA-256 against the release SHA256SUMS when present, and install it.
#
# Usage:  curl -fsSL https://raw.githubusercontent.com/Gost-co/termagent/main/install.sh | sh
#         ./install.sh [install-dir]
# Default install dir: $TERMAGENT_BIN_DIR or ~/.local/bin
# Mirror/testing override: TERMAGENT_RELEASE_BASE (default: GitHub releases)
set -eu

REPO="Gost-co/termagent"
BIN_DIR="${1:-${TERMAGENT_BIN_DIR:-$HOME/.local/bin}}"
BASE="${TERMAGENT_RELEASE_BASE:-https://github.com/$REPO/releases/latest/download}"

command -v curl >/dev/null 2>&1 || {
    echo "install.sh: curl is required but not found." >&2
    echo "Build from source instead:" >&2
    echo "  git clone https://github.com/$REPO && cd termagent && cargo build --release" >&2
    exit 1
}

case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) ASSETS="termagent-linux-x86_64-musl.tar.gz termagent-linux-x86_64" ;;
    Darwin-arm64) ASSETS="termagent-macos-arm64" ;;
    *)
        echo "install.sh: no prebuilt binary for $(uname -s)-$(uname -m)." >&2
        echo "Build from source instead:" >&2
        echo "  git clone https://github.com/$REPO && cd termagent && cargo build --release" >&2
        exit 1
        ;;
esac

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT INT TERM

ASSET=""
for a in $ASSETS; do
    if curl -fsSL -o "$WORK/$a" "$BASE/$a" 2>/dev/null; then
        ASSET="$a"
        break
    fi
done
if [ -z "$ASSET" ]; then
    echo "install.sh: download failed — no release asset reachable at $BASE" >&2
    echo "No published release yet, or no network. Build from source instead:" >&2
    echo "  git clone https://github.com/$REPO && cd termagent && cargo build --release" >&2
    exit 1
fi

# A release asset is installable only after its checksum has been verified.
# Missing SHA256SUMS, a missing asset entry, or no hash tool are all fatal.
if ! curl -fsSL -o "$WORK/SHA256SUMS" "$BASE/SHA256SUMS" 2>/dev/null; then
    echo "install.sh: SHA256SUMS is missing — refusing to install $ASSET." >&2
    exit 1
fi
expected=$(awk -v a="$ASSET" '$2 == a || $2 == "*"a {print $1; exit}' "$WORK/SHA256SUMS")
if [ -z "$expected" ]; then
    echo "install.sh: SHA256SUMS has no entry for $ASSET — refusing to install." >&2
    exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$WORK/$ASSET" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
    actual=$(shasum -a 256 "$WORK/$ASSET" | awk '{print $1}')
else
    echo "install.sh: no SHA-256 tool found — refusing to install $ASSET." >&2
    exit 1
fi
if [ -z "$actual" ] || [ "$actual" != "$expected" ]; then
    echo "install.sh: checksum mismatch for $ASSET — refusing to install." >&2
    exit 1
fi
echo "checksum ok ($ASSET)"

case "$ASSET" in
    *.tar.gz)
        tar -xzf "$WORK/$ASSET" -C "$WORK"
        BIN="$WORK/termagent"
        ;;
    *)
        BIN="$WORK/$ASSET"
        ;;
esac

mkdir -p "$BIN_DIR"
install -m 0755 "$BIN" "$BIN_DIR/termagent"
echo "installed: $BIN_DIR/termagent"
case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) echo "note: $BIN_DIR is not on your PATH — add it or run the binary by full path." ;;
esac
