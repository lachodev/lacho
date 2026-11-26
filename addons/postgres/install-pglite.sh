#!/usr/bin/env bash
# Install our own placed Postgres build where deploy stitching finds it:
#   .toolchain/lacho-postgres.backends.wasm   (merged into guests, one memory,
#                                              a backend per connection)
#   .toolchain/pglite-own-prefix/             (share/lib tree matching it)
# `lacho-postgres.own.wasm`, the one-backend build, is left as it is: a host
# from before backends loads that one, and `.toolchain` is shared.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TC="$(cd "$ROOT/.toolchain" && pwd -P)"
OUT="$TC/pglite-build-out"
[ -f "$OUT/pglite.wasi" ] || { echo "missing $OUT/pglite.wasi (run build-pglite.sh)" >&2; exit 1; }
[ -f "$OUT/pglite-wasi.tar.xz" ] || { echo "missing $OUT/pglite-wasi.tar.xz" >&2; exit 1; }
# A build the pool cannot place backends of is not installed (.toolchain is
# shared: the engine there stays as it is).
python3 - "$OUT/pglite.wasi" <<'PY' || { echo "[pglite] $OUT/pglite.wasi lacks the backend exports; not installed" >&2; exit 1; }
import sys
d = open(sys.argv[1], "rb").read()
def leb(p):
    r = s = 0
    while True:
        b = d[p]; p += 1; r |= (b & 0x7f) << s; s += 7
        if not b & 0x80:
            return r, p
names, p = set(), 8
while p < len(d):
    sid = d[p]; size, q = leb(p + 1); end = q + size
    if sid == 7:
        n, q = leb(q)
        for _ in range(n):
            ln, q = leb(q); names.add(d[q:q + ln].decode()); q += ln + 1; _, q = leb(q)
    p = end
need = {"pgl_attach", "pgl_idle_signals", "pgl_backend_exit", "__stack_pointer", "pgl_stack_rebase"}
missing = sorted(need - names)
if missing:
    print("missing exports:", ", ".join(missing)); sys.exit(1)
PY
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
# The time zone database: the build does not make it (GETZIC=false).
ZIC="$(command -v zic || true)"
[ -n "$ZIC" ] || { echo "[pglite] zic is needed for the time zone database" >&2; exit 1; }
"$ZIC" -d "$TC/pglite-own-prefix.new/share/postgresql/timezone" \
  "$TC/src/pglite-build/postgresql-REL_17_5_WASM/src/timezone/data/tzdata.zi"
rm -rf "$TC/pglite-own-prefix"
mv "$TC/pglite-own-prefix.new" "$TC/pglite-own-prefix"
# Every backend keeps its own copy of the module's writable static memory,
# from `pgl_private_start` (the marker in pg_main.c) on. That is only right
# when the marker is the first byte of .data: the last data segment.
python3 - "$OUT/pglite.wasi" <<'PY' || { echo "[pglite] the build's .data does not start with pgl_private_start_marker" >&2; exit 1; }
import sys
d = open(sys.argv[1], "rb").read()
def leb(p):
    r = s = 0
    while True:
        b = d[p]; p += 1; r |= (b & 0x7f) << s; s += 7
        if not b & 0x80:
            return r, p
p, last = 8, None
while p < len(d):
    sid = d[p]; size, q = leb(p + 1); end = q + size
    if sid == 11:
        n, q = leb(q)
        for _ in range(n):
            flags, q = leb(q)
            if flags == 2:
                _, q = leb(q)
            if flags in (0, 2):
                q += 1; off, q = leb(q); q += 1
            ln, q = leb(q)
            if flags in (0, 2):
                last = (off, d[q:q + 4])
            q += ln
    p = end
sys.exit(0 if last and last[1] == bytes([0x50, 0x4c, 0, 0]) else 1)
PY
cp "$OUT/pglite.wasi" "$TC/lacho-postgres.backends.wasm.new"
mv "$TC/lacho-postgres.backends.wasm.new" "$TC/lacho-postgres.backends.wasm"
echo "[pglite] installed $TC/lacho-postgres.backends.wasm ($(wc -c < "$TC/lacho-postgres.backends.wasm" | tr -d ' ') bytes) + pglite-own-prefix"
