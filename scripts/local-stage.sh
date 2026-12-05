#!/usr/bin/env bash
set -euo pipefail

# Build a local release binary of blirp (with embedded web UI) for safe pre-release testing.
# Options:
#   --sandbox     Run the built binary in an isolated temporary BLIRP_HOME on a free port
#   --install     Immediately install via `blirp update --from-local` (with automatic backup)
#   --skip-build  Reuse the existing target/release/blirp binary

SANDBOX=0
INSTALL=0
SKIP_BUILD=0

for arg in "$@"; do
  case "$arg" in
    --sandbox) SANDBOX=1 ;;
    --install) INSTALL=1 ;;
    --skip-build) SKIP_BUILD=1 ;;
    *) echo "Unknown argument: $arg" >&2; exit 2 ;;
  esac
done

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_PATH="$REPO_ROOT/target/release/blirp"

cd "$REPO_ROOT"

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  echo "==> Building web UI (pnpm -C web build)..."
  pnpm -C web build
  echo "==> Building release daemon (cargo build --release -p blirp)..."
  cargo build --release -p blirp
fi

if [[ ! -x "$BIN_PATH" ]]; then
  echo "Release binary not found at $BIN_PATH" >&2
  exit 1
fi

VER_OUT="$("$BIN_PATH" --version)"
if [[ "$VER_OUT" != blirp\ * ]]; then
  echo "Pre-flight --version check failed: $VER_OUT" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  HASH="$(sha256sum "$BIN_PATH" | awk '{print $1}')"
else
  HASH="$(shasum -a 256 "$BIN_PATH" | awk '{print $1}')"
fi

echo ""
echo "Ready: $VER_OUT (sha256: ${HASH:0:7})"
echo "Binary: $BIN_PATH"

if [[ "$SANDBOX" -eq 1 ]]; then
  SANDBOX_HOME="$(mktemp -d "${TMPDIR:-/tmp}/blirp-sandbox-XXXXXX")"
  echo ""
  echo "==> Starting isolated sandbox daemon in $SANDBOX_HOME (Ctrl+C to stop)..."
  echo "    Real ~/.blirp and active sessions are NOT touched."
  BLIRP_HOME="$SANDBOX_HOME" BLIRP_LOOPBACK_ONLY=1 exec "$BIN_PATH" daemon --port 0
fi

if [[ "$INSTALL" -eq 1 ]]; then
  echo ""
  echo "==> Installing local build with automatic rollback backup..."
  exec "$BIN_PATH" update --from-local "$BIN_PATH"
fi

echo ""
echo "Next steps:"
echo "  1. In blirp -> Settings -> About -> Local dev build, set path to: $REPO_ROOT"
echo "     Then click 'Install local build' (or click the top banner)."
echo "  2. Or preview safely in isolation:  ./scripts/local-stage.sh --sandbox --skip-build"
echo "  3. Or bootstrap from CLI right now: ./scripts/local-stage.sh --install --skip-build"
