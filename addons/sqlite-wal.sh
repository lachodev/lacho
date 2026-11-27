#!/usr/bin/env bash
# SQLite's amalgamation turns WAL off on WASI ("requires shared memory APIs").
# Our engine keeps the wal-index on its heap (the "unix-excl" VFS), so WAL
# works: readers and the writer do not block each other. This writes a copy
# of libsqlite3-sys with that one switch removed and prints the cargo
# `--config` that patches it in.
#   usage: PATCH_ARGS=($("$ROOT/sqlite-wal.sh" "$ROOT"))
set -euo pipefail
ROOT="$1"
VERSION="$(awk '/^name = "libsqlite3-sys"/{getline; gsub(/version = |"/,""); print; exit}' "$ROOT/Cargo.lock")"
[[ -n "$VERSION" ]] || { echo "[addons] libsqlite3-sys is not in $ROOT/Cargo.lock" >&2; exit 1; }
DEST="$ROOT/target/libsqlite3-sys-wal-$VERSION"
if [[ ! -f "$DEST/.patched" ]]; then
  (cd "$ROOT" && ${CARGO:-cargo} fetch >&2)
  SRC="$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/libsqlite3-sys-"$VERSION" 2>/dev/null | head -1)"
  [[ -d "$SRC" ]] || { echo "[addons] libsqlite3-sys-$VERSION is not in the cargo registry" >&2; exit 1; }
  rm -rf "$DEST" && mkdir -p "$(dirname "$DEST")" && cp -R "$SRC" "$DEST"
  chmod -R u+w "$DEST"
  rm -f "$DEST/.cargo-checksum.json" "$DEST/.cargo_vcs_info.json"
  C="$DEST/sqlite3/sqlite3.c"
  grep -q '^# define SQLITE_OMIT_WAL 1' "$C" || { echo "[addons] sqlite3.c no longer has the WASI WAL switch" >&2; exit 1; }
  sed -i.orig -e '/^# undef SQLITE_OMIT_WAL$/d' -e '/^# define SQLITE_OMIT_WAL 1/d' "$C"
  rm -f "$C.orig"
  touch "$DEST/.patched"
fi
echo "--config"
echo "patch.crates-io.libsqlite3-sys.path=\"$DEST\""
