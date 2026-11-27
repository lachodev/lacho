#!/usr/bin/env bash
# Build our own WASI Postgres (pglite) that links with --import-memory and
# --global-base, so deploy can place it in the guest's memory like SQLite and
# Valkey. One-time / rare artifact, not a per-deploy step.
#
# Source: electric-sql/pglite-build checkout at .toolchain/src/pglite-build
# (postgres tree already patched; pglite-wasm/build.sh carries the Lacho link
# flags). Runs in a real alpine:3.21 amd64 container instead of the upstream
# alpine-proot wrapper.
#
# Output: .toolchain/pglite-build-out/{pglite.wasi,pglite-wasi.tar.xz,build.log}
#
# A release build by default: Postgres compiled at -O2, no debug output.
# PGLITE_DEBUG=1 builds for debugging instead: -O0 with debug info, and
# pglite's trace on stderr.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TC="$(cd "$ROOT/.toolchain" && pwd -P)"
SRC="$TC/src/pglite-build"
OUT="$TC/pglite-build-out"
CMA_MB="${CMA_MB:-2}"
# Lowest address Postgres data may use; the guest + SQLite + Valkey sit below.
PG_GLOBAL_BASE="${PG_GLOBAL_BASE:-83886080}"  # 80 MiB slot
if [ "${PGLITE_DEBUG:-0}" = 1 ]; then
  PG_DEBUG=true PG_COPTS="-O0 -g3"
else
  PG_DEBUG=false PG_COPTS="-O2 -g0"
fi
mkdir -p "$OUT"

[[ -f "$SRC/wasm-build.sh" ]] || { echo "missing $SRC" >&2; exit 1; }

# Inner build runs detached so it survives the calling shell.
cat > "$OUT/inner.sh" <<'IN'
set -euo pipefail
apk add --no-cache tar file lz4 xz git patch bison flex findutils binutils \
  coreutils libffi tzdata-utils curl perl nodejs make autoconf automake \
  libtool pkgconfig python3 wget >/dev/null

# Copy the tree off the macOS bind mount (case + AppleDouble files).
mkdir -p /workspace
tar -C /src --exclude="._*" --exclude=".DS_Store" -cf - . | tar -C /workspace -xf -
cd /workspace

PG_BRANCH=REL_17_5_WASM
SDK_URL=https://github.com/pygame-web/portable-sdk/releases/download/3.1.74.7bi/python3.13-wasm-sdk-alpine-3.21.tar.lz4
if [ ! -d /tmp/sdk/wasisdk ]; then
  echo "[pglite] fetching portable sdk"
  # cached on the host across runs
  [ -s /out/sdk.tar.lz4 ] || { wget -q "$SDK_URL" -O /out/sdk.tar.lz4.part && mv /out/sdk.tar.lz4.part /out/sdk.tar.lz4; }
  (cd / && lz4 -dc /out/sdk.tar.lz4 | tar x)
  (cd / && tar xf /workspace/portable/wasi-sdk-25.tar.xz \
        && tar xf /workspace/portable/wasi-sdk-25.0-x86_64-linux.tar.xz)
  cp -a /tmp/sdk/wasisdk/wasi-sdk-25.0-x86_64-linux/. /tmp/sdk/wasisdk/upstream/
fi
# glibc loader + libs for the SDK's prebuilt helpers (what alpine-proot provided).
tar -xjf /workspace/portable/libx86_64.tar.bz2 -C /
[ -e /usr/bin/python3 ] || ln -s /tmp/sdk/devices/x86_64/usr/bin/python3 /usr/bin/python3
touch /alpine /tmp/sdk/dev

cat > /tmp/portable.opts <<END
export PG_VERSION=17.5
export PG_BRANCH=$PG_BRANCH
export CMA_MB=$CMA_MB
export PG_GLOBAL_BASE=$PG_GLOBAL_BASE
export SDKROOT=/tmp/sdk
export DEBUG=$PG_DEBUG
# The C compiler's optimization (build-pgcore.sh passes it to wasi-c).
export COPTS="$PG_COPTS"
export LOPTS="$PG_COPTS"
export CI=true
export WASI=true
export NATIVE=false
export PGROOT=/tmp/pglite
export PGCRYPTO=false
export USE_ICU=false
export GETZIC=false
export ZIC=/usr/sbin/zic
# make otherwise runs -j 1 (slow under amd64 emulation)
export NCPU=$(nproc)
END
. /tmp/portable.opts

[ -f pglite-wasm/build.sh ] || cp -R pglite-$PG_BRANCH/* pglite-wasm/
# wasm-build.sh links with pglite-$PG_BRANCH/. In the checkout that is a
# link to the stock pglite-REL_17_4_WASM glue, which has no backends: point
# it at pglite-wasm/, our glue (here, in the copy; the checkout stays).
rm -rf "pglite-$PG_BRANCH"
ln -s pglite-wasm "pglite-$PG_BRANCH"
# Nothing of an earlier build may pass for this one's.
rm -f /out/pglite.wasi /out/pglite-wasi.tar.xz /out/pg_dump.wasi /tmp/sdk/dist/pglite.wasi
cd /workspace
./wasm-build.sh contrib extra || echo "[pglite] wasm-build.sh exit $?"

for f in /tmp/sdk/dist/pglite.wasi /tmp/sdk/dist/pglite-wasi.tar.xz /tmp/sdk/dist/pg_dump.wasi; do
  [ -f "$f" ] && cp -v "$f" /out/
done
[ -f /out/pglite.wasi ] || { echo "[pglite] FAILED: no pglite.wasi"; exit 1; }
# The pool needs these: without them a backend cannot be placed.
python3 - /out/pglite.wasi <<'PY' || { echo "[pglite] FAILED: the build lacks the backend exports"; exit 1; }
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
echo "[pglite] OK $(wc -c < /out/pglite.wasi) bytes"
IN
docker rm -f lacho-pglite-build >/dev/null 2>&1 || true
docker run -d --name lacho-pglite-build --platform linux/amd64 \
  -v "$SRC:/src:ro" \
  -v "$OUT:/out" \
  -e CMA_MB="$CMA_MB" -e PG_GLOBAL_BASE="$PG_GLOBAL_BASE" \
  -e PG_DEBUG="$PG_DEBUG" -e PG_COPTS="$PG_COPTS" \
  alpine:3.21 sh -c 'apk add --no-cache bash >/dev/null && exec bash /out/inner.sh > /out/build.log 2>&1' >/dev/null
echo "[pglite] building in container lacho-pglite-build (debug=$PG_DEBUG, $PG_COPTS); log: $OUT/build.log"
[ "${FOLLOW:-1}" = 1 ] || exit 0
code=$(docker wait lacho-pglite-build)
docker rm lacho-pglite-build >/dev/null 2>&1 || true
tail -5 "$OUT/build.log"
[ "$code" = 0 ] || exit "$code"
"$(dirname "$0")/install-pglite.sh"
