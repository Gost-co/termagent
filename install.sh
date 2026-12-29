#!/bin/sh
# TermAgent installer: fetch the prebuilt binary for this platform from the
# latest GitHub Release. Usage: ./install.sh [install-dir]
# Default install dir: $TERMAGENT_BIN_DIR or ~/.local/bin
set -eu

REPO="Gost-co/termagent"
BIN_DIR="${1:-${TERMAGENT_BIN_DIR:-$HOME/.local/bin}}"

case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) ASSET="termagent-linux-x86_64" ;;
    Darwin-arm64) ASSET="termagent-macos-arm64" ;;
    *)
        echo "install.sh: no prebuilt binary for $(uname -s)-$(uname -m)." >&2
        echo "Build from source instead:" >&2
        echo "  git clone https://github.com/$REPO && cd termagent && cargo build --release" >&2
        exit 1
        ;;
esac

URL="https://github.com/$REPO/releases/latest/download/$ASSET"
TMP="$(mktemp)"
trap 'rm -f "$TMP"' EXIT INT TERM

curl -fsSL -o "$TMP" "$URL" || {
    echo "install.sh: download failed: $URL" >&2
    echo "No published release yet, or no network. Build from source instead:" >&2
    echo "  git clone https://github.com/$REPO && cd termagent && cargo build --release" >&2
    exit 1
}

mkdir -p "$BIN_DIR"
install -m 0755 "$TMP" "$BIN_DIR/termagent"
echo "installed: $BIN_DIR/termagent"
case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) echo "note: $BIN_DIR is not on your PATH — add it or run the binary by full path." ;;
esac
