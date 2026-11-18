#!/usr/bin/env bash
# Link SQLite and Valkey into their fixed slots of the one-wasm engine band
# (see crates/runtime/src/merge.rs ENGINE_BAND). Each engine imports the
# guest's memory, puts data+stack at its slot base and claims libc heap only
# up to its slot end, so engines never touch the guest or each other.
#   .toolchain/lacho-sqlite.placed.wasm   slot [64 MiB, 72 MiB)
#   .toolchain/lacho-valkey.placed.wasm   slot [72 MiB, 80 MiB)
# Postgres takes the slot from 80 MiB (addons/postgres/build-pglite.sh).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
ENGINE="$(cd "$ROOT/.." && pwd)"
TC="$ENGINE/.toolchain"
MIB=$((1024 * 1024))
export WASI_SYSROOT="$TC/wasi-sysroot-27.0"
# SQLite's WAL code is compiled against WASI's mmap emulation header.
export CFLAGS_wasm32_wasip1="--sysroot=${WASI_SYSROOT} -D_WASI_EMULATED_MMAN -include sys/mman.h"
export CC_wasm32_wasip1="${CC_wasm32_wasip1:-clang}"
# macOS ar writes an index rust-lld cannot read for wasm objects.
if [[ -z "${AR_wasm32_wasip1:-}" ]]; then
  AR_wasm32_wasip1="$(rustup run stable rustc --print sysroot)/lib/rustlib/$(rustup run stable rustc -vV | sed -n 's/^host: //p')/bin/llvm-ar"
  [[ -x "$AR_wasm32_wasip1" ]] || { echo "need llvm-ar: rustup component add llvm-tools --toolchain stable" >&2; exit 1; }
  export AR_wasm32_wasip1
fi
export CARGO_TARGET_DIR="$ROOT/target/placed"
CARGO="${CARGO:-cargo +stable}"

# SQLite with WAL (see sqlite-wal.sh). The patch rewrites Cargo.lock: put
# the committed one back when the build ends.
mkdir -p "$ROOT/target"
cp "$ROOT/Cargo.lock" "$ROOT/target/Cargo.lock.keep"
trap 'cp "$ROOT/target/Cargo.lock.keep" "$ROOT/Cargo.lock"' EXIT
PATCH_ARGS=($(CARGO="$CARGO" "$ROOT/sqlite-wal.sh" "$ROOT"))

# `__stack_pointer` is exported so the host can give each of an engine's
# threads a C stack of its own.
place() {
  local crate=$1 out=$2 base=$3 end=$4
  echo "[addons] placing $crate at [$((base / MIB)) MiB, $((end / MIB)) MiB)"
  RUSTFLAGS="-C link-arg=--import-memory -C link-arg=--export-memory \
    -C link-arg=--global-base=$base \
    -C link-arg=--initial-memory=$end \
    -C link-arg=-zstack-size=65536 \
    -C link-arg=--export=__heap_base -C link-arg=--export=__heap_end \
    -C link-arg=--export=__stack_pointer" \
    $CARGO build --release --target wasm32-wasip1 -p "$crate" --manifest-path "$ROOT/Cargo.toml" "${PATCH_ARGS[@]}"
  local raw="$CARGO_TARGET_DIR/wasm32-wasip1/release/${crate//-/_}.wasm"
  cp "$raw" "$TC/$out.new" && mv "$TC/$out.new" "$TC/$out"
  echo "[addons] $out = $(wc -c < "$TC/$out" | tr -d ' ') bytes"
}

place lacho-sqlite lacho-sqlite.placed.wasm $((64 * MIB)) $((72 * MIB))
place lacho-valkey lacho-valkey.placed.wasm $((72 * MIB)) $((80 * MIB))
