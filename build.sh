#!/usr/bin/env bash
# Builds dist/affiliate-shopee.oxid with the toolchain of docs/PLUGINS_GUIDE.md
# ("Compiling the Example Plugin (Rust + Docker)"): rust:1.85-slim + wasm32.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT="$HERE/dist"
mkdir -p "$OUT"

command -v docker >/dev/null || { echo "build.sh: docker not found" >&2; exit 2; }

docker run --rm \
  -v "$HERE:/work" -w /work \
  rust:1.85-slim bash -c "
    rustup target add wasm32-unknown-unknown >/dev/null 2>&1 &&
    cargo build --release --target wasm32-unknown-unknown --quiet"

STAGE="$(mktemp -d)"
cp "$HERE/manifest.json" "$STAGE/manifest.json"
cp "$HERE/target/wasm32-unknown-unknown/release/oxid_store_plugin_affiliate_shopee.wasm" "$STAGE/plugin.wasm"
OUT="$OUT" STAGE="$STAGE" NAME="affiliate-shopee.oxid" python3 -c 'import os,zipfile; out=os.environ["OUT"]; z=zipfile.ZipFile(os.path.join(out,os.environ["NAME"]),"w",zipfile.ZIP_DEFLATED); [z.write(os.path.join(os.environ["STAGE"],f),f) for f in ("manifest.json","plugin.wasm")]; z.close()'
rm -rf "$STAGE"
echo "wrote $OUT/affiliate-shopee.oxid"
