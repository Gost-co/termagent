#!/bin/sh
# Integration checks for install.sh's mandatory checksum verification.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT INT TERM
FIXTURES="$TMP/fixtures"
FAKE_BIN="$TMP/bin"
mkdir -p "$FIXTURES" "$FAKE_BIN"
REAL_PATH=$PATH

cat >"$FIXTURES/termagent-linux-x86_64" <<'EOF'
#!/bin/sh
echo fake-termagent
EOF
chmod +x "$FIXTURES/termagent-linux-x86_64"

cat >"$FAKE_BIN/uname" <<'EOF'
#!/bin/sh
case "$1" in
    -s) echo Linux ;;
    -m) echo x86_64 ;;
    *) exit 1 ;;
esac
EOF
cat >"$FAKE_BIN/curl" <<'EOF'
#!/bin/sh
out=
url=
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) out=$2; shift 2 ;;
        -*) shift ;;
        *) url=$1; shift ;;
    esac
done
case "$url" in
    */SHA256SUMS)
        [ "${FAKE_SUMS:-present}" = present ] || exit 1
        cp "$FIXTURE_DIR/SHA256SUMS" "$out"
        ;;
    */termagent-linux-x86_64-musl.tar.gz)
        exit 1
        ;;
    */termagent-linux-x86_64)
        cp "$FIXTURE_DIR/termagent-linux-x86_64" "$out"
        ;;
    *)
        exit 1
        ;;
esac
EOF
chmod +x "$FAKE_BIN/uname" "$FAKE_BIN/curl"

run_installer() {
    sums_mode=$1
    bin_dir=$2
    FAKE_SUMS=$sums_mode \
    FIXTURE_DIR=$FIXTURES \
    TERMAGENT_RELEASE_BASE=https://fake.invalid \
    TERMAGENT_BIN_DIR=$bin_dir \
    PATH="$FAKE_BIN:$REAL_PATH" \
        sh "$ROOT/install.sh" >"$TMP/install.log" 2>&1
}

# Missing SHA256SUMS must be fatal, not an invitation to install unverified.
printf '%s  termagent-linux-x86_64\n' "$(sha256sum "$FIXTURES/termagent-linux-x86_64" | awk '{print $1}')" >"$FIXTURES/SHA256SUMS"
if run_installer missing "$TMP/missing-sums"; then
    echo "missing SHA256SUMS was accepted" >&2
    exit 1
fi
[ ! -e "$TMP/missing-sums/termagent" ]

# A sums file without the selected asset must also be fatal.
printf '%s  another-asset\n' "$(sha256sum "$FIXTURES/termagent-linux-x86_64" | awk '{print $1}')" >"$FIXTURES/SHA256SUMS"
if run_installer present "$TMP/missing-entry"; then
    echo "missing asset entry was accepted" >&2
    exit 1
fi
[ ! -e "$TMP/missing-entry/termagent" ]

# The valid path still installs and verifies the selected asset.
printf '%s  termagent-linux-x86_64\n' "$(sha256sum "$FIXTURES/termagent-linux-x86_64" | awk '{print $1}')" >"$FIXTURES/SHA256SUMS"
run_installer present "$TMP/valid"
[ -x "$TMP/valid/termagent" ]
"$TMP/valid/termagent" | grep -q fake-termagent

echo "install.sh checksum tests passed"
