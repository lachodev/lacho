# Valkey addon (kind `valkey`)

Public name is **Valkey** (Redis-compatible). The sibling WASM is
`lacho-valkey.wasm`. Tenants never see wasm; apps use `ioredis` / `node-redis`
against `redis://127.0.0.1:6379`.

```bash
./build.sh
# → ../.toolchain/lacho-valkey.wasm
```

The module exports the existing Lacho C ABI (`lacho_addon_open` / `call` /
`close` / `abandon` / `alloc` / `free`). `call` method `wire` is RESP bytes
in, reply bytes out — a fake client, no listen, no `aeMain`.

The dataset lives in linear memory, so idle heap snap (`image/valkey.snap`)
is the hot wake. `rdbSave` writes `/data/dump.rdb` on dump / drop so a
discarded snap still cold-opens. Post-restore `open` does not `rdbLoad`
over the restored heap.

v1 commands are non-blocking (`PING`, `GET`/`SET`/`DEL`, hashes, lists
without `B*`). Pub/sub and blocking pops are later.
