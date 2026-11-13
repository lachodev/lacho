#!/usr/bin/env bash
# Install our own placed Postgres build where deploy stitching finds it:
#   .toolchain/lacho-postgres.own.wasm   (merged into guests, one memory)
#   .toolchain/pglite-own-prefix/        (share/lib tree matching that binary)
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TC="$(cd "$ROOT/.toolchain" && pwd -P)"
OUT="$TC/pglite-build-out"
[ -f "$OUT/pglite.wasi" ] || { echo "missing $OUT/pglite.wasi (run build-pglite.sh)" >&2; exit 1; }
[ -f "$OUT/pglite-wasi.tar.xz" ] || { echo "missing $OUT/pglite-wasi.tar.xz" >&2; exit 1; }
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
tar -xJf "$OUT/pglite-wasi.tar.xz" -C "$tmp"
src="$tmp/tmp/pglite"
[ -d "$src/share/postgresql" ] || src="$tmp/pglite"
[ -d "$src/share/postgresql" ] || { echo "unexpected tarball layout" >&2; exit 1; }
rm -rf "$TC/pglite-own-prefix.new"
cp -R "$src" "$TC/pglite-own-prefix.new"
# Same SQL-only extension stubs as the sibling prefix (addons/build.sh).
EXT="$ROOT/addons/postgres/extensions"
mkdir -p "$TC/pglite-own-prefix.new/share/postgresql/extension"
cp "$EXT/pgcrypto.control" "$EXT/pgcrypto--1.3.sql" "$EXT/vector.control" "$EXT/vector--0.8.0.sql" \
  "$TC/pglite-own-prefix.new/share/postgresql/extension/"
cp "$OUT/pglite.wasi" "$TC/pglite-own-prefix.new/bin/pglite.wasi"
rm -rf "$TC/pglite-own-prefix"
mv "$TC/pglite-own-prefix.new" "$TC/pglite-own-prefix"
cp "$OUT/pglite.wasi" "$TC/lacho-postgres.own.wasm.new"
mv "$TC/lacho-postgres.own.wasm.new" "$TC/lacho-postgres.own.wasm"
echo "[pglite] installed $TC/lacho-postgres.own.wasm ($(wc -c < "$TC/lacho-postgres.own.wasm" | tr -d ' ') bytes) + pglite-own-prefix"
