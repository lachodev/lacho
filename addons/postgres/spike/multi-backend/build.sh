#!/usr/bin/env bash
# Build the spike's Postgres wasm: the pglite build plus engine/*.diff and
# engine/pgl_attach.c. Only the changed Postgres files are recompiled, in a
# container of the staged build image (a `docker commit` of the
# build-pglite.sh container after the Postgres tree was compiled).
#
# Output: .toolchain/pglite-build-out/spike-multi-backend/pglite-mb.wasi
# Nothing the product loads is written.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../../../.." && pwd)"
TC="$(cd "$ROOT/.toolchain" && pwd -P)"
IMAGE="${IMAGE:-lacho-pglite-stage:latest}"
OUT="${OUT:-$TC/pglite-build-out/spike-multi-backend}"
mkdir -p "$OUT"
docker image inspect "$IMAGE" >/dev/null 2>&1 || { echo "missing docker image $IMAGE" >&2; exit 1; }

docker run --rm --platform linux/amd64 \
  -v "$HERE/engine:/spike:ro" \
  -v "$TC/src/pglite-build/pglite-wasm:/pglite-wasm:ro" \
  -v "$OUT:/out" \
  "$IMAGE" bash -c '
set -euo pipefail
PG=/workspace/postgresql-REL_17_5_WASM
# pglite glue as the product build has it, then the spike on top.
cp /pglite-wasm/*.c /pglite-wasm/*.h /pglite-wasm/build.sh /workspace/pglite-wasm/
cp /spike/pgl_attach.c /workspace/pglite-wasm/
(cd /workspace && patch -p1 < /spike/pglite-wasm.diff)
(cd $PG && patch -p1 < /spike/postgres.diff)
cp $PG/src/include/port/wasm_common.h /tmp/pglite/include/wasm_common.h
cp $PG/src/include/port/wasm_common.h /tmp/pglite/include/postgresql/server/port/wasm_common.h
# make has no header dependencies here: the shmget change is in a header.
touch $PG/src/backend/port/sysv_shmem.c
sed -i "s/PG_GLOBAL_BASE=8388608$/PG_GLOBAL_BASE=83886080/" /tmp/pglite/pgopts.sh /tmp/sdk/build/wasi/pg-make.sh
(cd /tmp/sdk/build/wasi && bash ./pg-make.sh) > /out/make.log 2>&1
cd /workspace
set +u   # the sdk shell setup reads unset variables
. /tmp/pglite/pgopts.sh
. /tmp/sdk/wasm32-wasi-shell.sh
./pglite-wasm/build.sh > /out/link.log 2>&1 || true
[ -f /tmp/sdk/dist/pglite.wasi ] || { echo "link failed, see link.log" >&2; exit 1; }
cp /tmp/sdk/dist/pglite.wasi /out/pglite-mb.wasi
'
echo "[spike] built $OUT/pglite-mb.wasi ($(wc -c < "$OUT/pglite-mb.wasi" | tr -d ' ') bytes)"
