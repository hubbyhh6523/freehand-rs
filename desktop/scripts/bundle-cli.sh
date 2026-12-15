#!/bin/sh
# Build on each target OS/architecture. Never copy a developer's home, settings or credentials into the bundle.
# The bundled CLI is the Rust binary (web assets embedded); FREEHAND_TARGET cross-builds for a Rust target triple
# (the matching C toolchain for ring/rusqlite must be configured, e.g. CC_<target> and the target linker).
set -eu
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:$PATH"
if [ -n "${FREEHAND_TARGET:-}" ]; then
  cargo build --release --target "$FREEHAND_TARGET"
  bin="target/$FREEHAND_TARGET/release/freehand"
  case "$FREEHAND_TARGET" in *windows*) bin="$bin.exe" ;; esac
else
  cargo build --release
  bin="target/release/freehand"
  case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) bin="$bin.exe" ;; esac
fi
rm -rf desktop/runtime/freehand
mkdir -p desktop/runtime/freehand
cp "$bin" "desktop/runtime/freehand/$(basename "$bin")"
chmod +x "desktop/runtime/freehand/$(basename "$bin")"
if [ -z "${FREEHAND_TARGET:-}" ]; then
  FREEHAND_HOME="$(mktemp -d)" "desktop/runtime/freehand/$(basename "$bin")" --version
fi
