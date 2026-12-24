#!/usr/bin/env bash
# -------------------------------------------------------------------------------
# Leña Clean-Room Verification Script
#   Usage:
#     ./clean-room-test.sh              # Fast debug build + full test & smoke suite
#     ./clean-room-test.sh --release    # Full release-mode cargo install --locked check
#     ./clean-room-test.sh --keep       # Preserve sandbox directory on exit for inspection
#     ./clean-room-test.sh --check-reopen  # Also run warm reopen test (enable after MesoDB fix)
# -------------------------------------------------------------------------------

set -euo pipefail

REPO_ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" &>/dev/null && pwd)
cd "$REPO_ROOT"

PROFILE="debug"
KEEP_SANDBOX=false
CHECK_REOPEN=false

for arg in "$@"; do
    case "$arg" in
        --release) PROFILE="release" ;;
        --debug) PROFILE="debug" ;;
        --keep) KEEP_SANDBOX=true ;;
        --check-reopen) CHECK_REOPEN=true ;;
        -h|--help)
            sed -n '2,9p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 1
            ;;
    esac
done

EXPECTED_VERSION=$(awk -F'"' '/^version = "/ { print $2; exit }' Cargo.toml)
REAL_HOME="$HOME"
SANDBOX=$(mktemp -d "${TMPDIR:-/tmp}/lena-clean-room.XXXXXX")

cleanup() {
    local status=$?
    if [ "$KEEP_SANDBOX" = true ]; then
        echo "[INFO] Sandbox preserved at: $SANDBOX"
    else
        rm -rf "$SANDBOX"
    fi
    exit "$status"
}
trap cleanup EXIT INT TERM

mkdir -p "$SANDBOX/bin" "$SANDBOX/home" "$SANDBOX/workdir" "$SANDBOX/db/cold" "$SANDBOX/db/dry"

# Strip directories that commonly hold previously installed `lena*` binaries while
# preserving system tools (go, clj-kondo, etc.).
build_clean_path() {
    local IFS=':'
    local parts=()
    local dir
    for dir in $PATH; do
        case "$dir" in
            "$REAL_HOME/.lena/bin"|"$REAL_HOME/.cargo/bin"|"$REPO_ROOT/target"*)
                continue
                ;;
        esac
        parts+=("$dir")
    done
    echo "$SANDBOX/bin:${parts[*]}"
}

CLEAN_PATH=$(build_clean_path)

run_isolated() {
    (
        cd "$SANDBOX/workdir"
        env HOME="$SANDBOX/home" PATH="$CLEAN_PATH" "$@"
    )
}

echo "=== [1/6] Workspace unit & integration tests (Rust + Go) ==="
cargo test --workspace --no-default-features
cargo test --workspace --all-features
(cd lena-adapter-go && go test -count=1 -race ./...)

echo "=== [2/6] Workspace Clippy (--all-targets, both feature sets) ==="
cargo clippy --workspace --all-targets --no-default-features
cargo clippy --workspace --all-targets --all-features

echo "=== [3/6] Staging clean-room binaries ($PROFILE) into $SANDBOX/bin ==="
if [ "$PROFILE" = "release" ]; then
    cargo install --path lena-cli --root "$SANDBOX" --locked --force
    cargo install --path lena-adapter-rust --root "$SANDBOX" --locked --force
    cargo install --path lena-adapter-clojure --root "$SANDBOX" --locked --force
    cargo install --path lena-adapter-treesitter --root "$SANDBOX" --locked --force
else
    cargo build --workspace --bins
    cp "$REPO_ROOT/target/debug/lena" \
       "$REPO_ROOT/target/debug/lena-adapter-rust" \
       "$REPO_ROOT/target/debug/lena-adapter-clojure" \
       "$REPO_ROOT/target/debug/lena-adapter-treesitter" \
       "$SANDBOX/bin/"
fi
(cd lena-adapter-go && go build -o "$SANDBOX/bin/lena-adapter-go" ./src)

echo "=== [4/6] Verifying strict clean-room isolation & version parity ==="
RESOLVED_LENA=$(run_isolated which lena)
if [ "$RESOLVED_LENA" != "$SANDBOX/bin/lena" ]; then
    echo "[ERROR] Isolation breach: 'which lena' resolved to '$RESOLVED_LENA' instead of '$SANDBOX/bin/lena'" >&2
    exit 1
fi

LENA_VER=$(run_isolated lena --version)
if [ "$LENA_VER" != "lena $EXPECTED_VERSION" ]; then
    echo "[ERROR] Expected 'lena $EXPECTED_VERSION', got '$LENA_VER'" >&2
    exit 1
fi

CHECK_OUT=$(run_isolated lena check "$REPO_ROOT" 2>&1)
echo "$CHECK_OUT"

if printf '%s\n' "$CHECK_OUT" | grep -Eqi "WARN|mismatch|not installed"; then
    echo "[ERROR] 'lena check' reported warnings, version drift, or missing adapters" >&2
    exit 1
fi

# Every resolved adapter line must point strictly inside $SANDBOX/bin/
OUTSIDE_ADAPTERS=$(printf '%s\n' "$CHECK_OUT" | grep "✔ \[" | grep -v "$SANDBOX/bin/" || true)
if [ -n "$OUTSIDE_ADAPTERS" ]; then
    echo "[ERROR] Adapter resolved outside clean-room sandbox:" >&2
    echo "$OUTSIDE_ADAPTERS" >&2
    exit 1
fi

ADAPTER_COUNT=$(printf '%s\n' "$CHECK_OUT" | grep -c "✔ \[" || true)
if [ "$ADAPTER_COUNT" -ne 10 ]; then
    echo "[ERROR] Expected 10 resolved adapters in 'lena check', found $ADAPTER_COUNT" >&2
    exit 1
fi

echo "=== [5/6] Clean-room indexing & snapshot smoke tests ==="
run_isolated lena --db-path "$SANDBOX/db/cold/db" index -A --strict "$REPO_ROOT"
run_isolated lena --db-path "$SANDBOX/db/dry/db" index -A --force --strict --dry-run "$REPO_ROOT"

if [ "$CHECK_REOPEN" = true ]; then
    echo "=== [5b/6] Warm incremental reopen check ==="
    WARM_OUT=$(run_isolated lena --db-path "$SANDBOX/db/cold/db" index -A --strict "$REPO_ROOT" 2>&1)
    echo "$WARM_OUT"
    if ! printf '%s\n' "$WARM_OUT" | grep -q "cached"; then
        echo "[ERROR] Expected warm incremental cache hits on reopen" >&2
        exit 1
    fi
fi

SNAP_OUT=$(run_isolated lena snapshot "$REPO_ROOT" -f xml -i "*/Cargo.toml" -x "lena-bench/**" -X "treesitter")
for expected in "lena-protocol/Cargo.toml" "lena-core/Cargo.toml" "lena-cli/Cargo.toml"; do
    if ! printf '%s\n' "$SNAP_OUT" | grep -q "$expected"; then
        echo "[ERROR] Snapshot missing expected file: $expected" >&2
        exit 1
    fi
done
if printf '%s\n' "$SNAP_OUT" | grep -Eq "lena-bench/Cargo\.toml|lena-adapter-treesitter/Cargo\.toml"; then
    echo "[ERROR] Snapshot failed to exclude filtered paths" >&2
    exit 1
fi

echo "=== [6/6] Clean-room verification PASSED (profile=$PROFILE, version=$EXPECTED_VERSION) ==="
