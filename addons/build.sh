#!/usr/bin/env bash
# Build addon WASMs → engine/.toolchain/lacho-{sqlite,postgres,valkey}.wasm
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
ENGINE="$(cd "$ROOT/.." && pwd)"
OUT="$ENGINE/.toolchain/lacho-sqlite.wasm"
WASI_SYSROOT="$ENGINE/.toolchain/wasi-sysroot-27.0"

export PATH="${ENGINE}/.toolchain:${HOME}/.cargo/bin:${PATH}"
export CARGO_TARGET_DIR="$ROOT/target"

if ! command -v rustup >/dev/null 2>&1; then
  echo "[addons] rustup not found" >&2
  exit 1
fi

if ! rustup target list --installed | grep -q wasm32-wasip1; then
  echo "[addons] adding rust target wasm32-wasip1..."
  rustup target add wasm32-wasip1
fi

if [[ ! -f "$WASI_SYSROOT/include/wasm32-wasip1/stdio.h" ]]; then
  echo "[addons] missing WASI sysroot at $WASI_SYSROOT" >&2
  exit 1
fi

export WASI_SYSROOT
# SQLite's WAL code is compiled against WASI's mmap emulation header.
export CFLAGS_wasm32_wasip1="--sysroot=${WASI_SYSROOT} -D_WASI_EMULATED_MMAN -include sys/mman.h"

if [[ -z "${CC_wasm32_wasip1:-}" ]]; then
  for candidate in \
    "${HOMEBREW_PREFIX:-/opt/homebrew}/opt/llvm/bin/clang" \
    /opt/homebrew/opt/llvm/bin/clang \
    /usr/local/opt/llvm/bin/clang
  do
    if [[ -x "$candidate" ]]; then
      export CC_wasm32_wasip1="$candidate"
      break
    fi
  done
fi

echo "[addons] building lacho-sqlite (wasm32-wasip1)..."
cd "$ROOT"
# SQLite with WAL (see sqlite-wal.sh). The patch rewrites Cargo.lock: put
# the committed one back when the build ends.
mkdir -p "$ROOT/target"
cp "$ROOT/Cargo.lock" "$ROOT/target/Cargo.lock.keep"
trap 'cp "$ROOT/target/Cargo.lock.keep" "$ROOT/Cargo.lock"' EXIT
PATCH_ARGS=($("$ROOT/sqlite-wal.sh" "$ROOT"))
cargo build --release --target wasm32-wasip1 -p lacho-sqlite "${PATCH_ARGS[@]}"

RAW="$CARGO_TARGET_DIR/wasm32-wasip1/release/lacho_sqlite.wasm"
[[ -f "$RAW" ]] || { echo "[addons] missing $RAW" >&2; exit 1; }

mkdir -p "$(dirname "$OUT")"
cp "$RAW" "$OUT"
echo "[addons] lacho-sqlite.wasm = $(wc -c < "$OUT" | tr -d ' ') bytes → $OUT"

# --- postgres (Electric WASI pglite) ---
PG_OUT="$ENGINE/.toolchain/lacho-postgres.wasm"
PG_PREFIX="$ENGINE/.toolchain/pglite-prefix"
PG_TAR="$ROOT/postgres/vendor/pglite-wasi-17.tar.gz"
PG_SHA="6d8a10634ebb2567759d23dbd25c02010a850d54b8fe9464d93b1e65e6068f0c"
PG_URL="https://github.com/elliots/go-pglite/raw/main/pglite-wasi-17.tar.gz"

if [[ ! -f "$PG_TAR" ]]; then
  echo "[addons] downloading pglite-wasi-17.tar.gz..."
  mkdir -p "$(dirname "$PG_TAR")"
  curl -fsSL -o "$PG_TAR" "$PG_URL"
fi
actual="$(shasum -a 256 "$PG_TAR" | awk '{print $1}')"
if [[ "$actual" != "$PG_SHA" ]]; then
  echo "[addons] pglite tarball checksum mismatch: $actual" >&2
  exit 1
fi
if [[ ! -f "$PG_OUT" || ! -d "$PG_PREFIX/share/postgresql" ]]; then
  echo "[addons] extracting pglite prefix..."
  tmp="$(mktemp -d)"
  tar -xzf "$PG_TAR" -C "$tmp"
  rm -rf "$PG_PREFIX"
  cp -R "$tmp/tmp/pglite" "$PG_PREFIX"
  rm -rf "$tmp"
  cp "$PG_PREFIX/bin/pglite.wasi" "$PG_OUT"
fi
# Stock WASI prefix ships plpgsql only. Install SQL-only pgcrypto stub so
# `CREATE EXTENSION pgcrypto` (Umami, etc.) succeeds; gen_random_uuid is core.
EXT_SRC="$ROOT/postgres/extensions"
EXT_DST="$PG_PREFIX/share/postgresql/extension"
mkdir -p "$EXT_DST"
cp "$EXT_SRC/pgcrypto.control" "$EXT_SRC/pgcrypto--1.3.sql" \
  "$EXT_SRC/vector.control" "$EXT_SRC/vector--0.8.0.sql" "$EXT_DST/"
echo "[addons] lacho-postgres.wasm = $(wc -c < "$PG_OUT" | tr -d ' ') bytes → $PG_OUT"

# --- valkey (RESP engine, Lacho ABI) ---
VK_OUT="$ENGINE/.toolchain/lacho-valkey.wasm"
echo "[addons] building lacho-valkey (wasm32-wasip1)..."
cargo build --release --target wasm32-wasip1 -p lacho-valkey "${PATCH_ARGS[@]}"
VK_RAW="$CARGO_TARGET_DIR/wasm32-wasip1/release/lacho_valkey.wasm"
[[ -f "$VK_RAW" ]] || { echo "[addons] missing $VK_RAW" >&2; exit 1; }
cp "$VK_RAW" "$VK_OUT"
echo "[addons] lacho-valkey.wasm = $(wc -c < "$VK_OUT" | tr -d ' ') bytes → $VK_OUT"
