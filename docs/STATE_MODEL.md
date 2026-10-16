# Lacho — State Model

**Status:** Current design (2026-07).  
**Goal:** Cold → hot for a whole app (guest + addons) in **under 100ms**, without
rebooting JS or rebuilding service state from scratch.

---

## 1. What “cold / hot” means

| | **Hot** | **Cold** |
|---|---|---|
| RAM | Live Wasmtime instances for the app guest **and** its addons | ~0 for that app |
| Disk | Same durable files as always | Memory images + service files |
| Next request | Call into live instances | Instantiate modules → **restore memory** → serve |

Cold is **not** “start the app again.” After the first boot of a deploy, every
subsequent cold wake is **restore**, not boot.

---

## 2. Pieces (isolation is at WASM level)

```
┌─────────────────────────────────────── one app slot ───────────────────────────────────────┐
│  guest.wasm / javy.wasm       lacho-sqlite.wasm       lacho-postgres.wasm   lacho-valkey.wasm│
│  (JS app heap)                (SQLite heap)           (PGlite heap)         (Valkey heap)    │
│         │                             │                      │                     │         │
│         └─────────────────────────────┴──── host imports ────┴─────────────────────┘         │
│                                    (in-process routing, no network)                          │
└──────────────────────────────────────────────────────────────────────────────────────────────┘
         │                              │                      │                     │
         ▼                              ▼                      ▼                     ▼
  image/guest.snap              image/sqlite.snap      {durable}/postgres/   image/valkey.snap
  (WASM memory snap)            (WASM memory snap)     (file-backed PGDATA   (WASM memory snap)
                                + sqlite/db.sqlite     CHECKPOINT/shutdown)  + valkey/dump.rdb
```

- **Guest** and **addons** are sibling WASM instances in the same process.
- No network stack between them. Host mediates opaque compact binary packets
  (`lacho_host::addon_call`); it does not parse addon payloads.
- Addon instructions consume the calling app request's remaining Wasmtime fuel.
  The host debits that amount from the guest Store, so guest + all addons are
  one CPU/accounting unit even though their memories are isolated.
- Guest and addon Stores also share one aggregate `runtime.memory` limiter.
  Initial memories and later growth all draw from the app package's allowance;
  three addons do not create three independent plan allowances.
- Snapshot code (`host/src/snapshot.rs`) is **runtime-agnostic**: it only
  knows Wasmtime `Instance` + memories + mutable globals. Javy is one consumer;
  reactor / future runtimes use the same helper.
- **`AddonBundle`** manages all declared addons with parallel wake:
  - **SQLite:** Restores `image/sqlite.snap` and rebinds the `/data/db.sqlite` file descriptor (< 1 ms).
  - **Valkey:** Restores `image/valkey.snap` (or boots from `/data/dump.rdb` RDB fallback if image is missing, ~1.4 ms).
  - **Postgres (PGlite):** File-backed PGDATA only; writes `guest.snap`, executes `CHECKPOINT` + `pgl_shutdown` on drop, and performs a clean cold open on wake (~50–60 ms).
  - Parallel wake runs guest and addon initialization concurrently on sibling threads so total wake time is `max(guest, addon)`.

### Execution scope

The app slot is also the concurrency/accounting boundary. Different app slots
may execute on different host cores. Requests within one slot are serialized
today; a guest call into an addon runs synchronously on that same worker. CPU,
memory, request, egress, snapshots, and durable addon files are attributed to
the app id, not billed as independent services. Scheduler/fairness work is
tracked in [`ROADMAP.md`](ROADMAP.md).

### Wizer (build-time only)

Wizer bakes **shared runtime init** into `javy.wasm` once at build. It is **not**
per-app durability. Per-app cold/hot is host memory snapshots.

---

## 3. Durability (what survives eviction)

| Concern | Mechanism |
|---|---|
| App JS heap / runtime state | `image/guest.snap` on idle / shutdown |
| SQLite WASM heap | `image/sqlite.snap` (rebinds `/data/db.sqlite` handle) |
| Valkey WASM heap + dump | `image/valkey.snap` + `/data/dump.rdb` fallback |
| Postgres relational state | File-backed `{durable}/postgres/` (CHECKPOINT + shutdown) |
| Lacho `checkpoint.bin` / `wal.log` | **Removed** — not used anymore |

On deploy, `image/` is invalidated (new program ≠ old heap).

### Storage models

- **File-backed SQLite:** pages live in `/data/db.sqlite`. After a memory snapshot restore, WASI file descriptors are rebound (`abandon` + `open` against the same files).
- **Valkey:** in-memory key-value dataset restored instantly via `image/valkey.snap` on idle/wake cycles (~1.4 ms), with durable RDB `/data/dump.rdb` fallback for cold starts.
- **Postgres (PGlite):** file-backed PGDATA under `{durable}/postgres/pglite/base/`. When idle, dirty buffers are flushed (`CHECKPOINT`) and shutdown cleanly. Wake performs a fresh instantiate + open against existing PGDATA (~50–60 ms).

---

## 4. Cold wake path (today)

```
idle TTL / LRU
    → save guest.snap + sqlite.snap
    → drop instances

next request
    → instantiate plugin + service modules (pooling + COW)
    → restore guest.snap        → skip JS boot
    → restore sqlite.snap       → abandon stale fds → reopen same files
    → serve
```

**Target:** end-to-end cold wake **&lt; 100ms** for guest + all declared addons,
independent of DB *logical* size (no full deserialize / no SQL replay of history).

---

## 5. Copy restore vs mmap (why size still matters today)

| Approach | What we do on restore | Cost |
|---|---|---|
| **Copy (today)** | Read `*.snap` bytes into a buffer, write into fresh instance memory | ~O(snapshot bytes) |
| **mmap / lazy fault (target)** | Map the snap file into the instance address space; OS faults pages on touch | ~O(1) setup; pay only for pages actually used |

Copy is correct and already skips reboot. It is **not** yet “flat vs size.”
mmap (or Wasmtime memory-image / `MemoryImage`-style mapping) is the next step
so a 200MB heap that only touches 2MB of pages on the first request stays fast.

Same idea for file-backed DB pages: SQLite already faults file pages lazily;
guest/service **heaps** should get the same treatment via mapped snapshots.

---

## 6. Migrations (deploy build / one-off run)

Managed SQL addons are reached from **jobs** via control’s private addon
gateway (`[addon_gw]`):

- **Deploy build** — injected `DATABASE_URL` while `pnpm build` / migrate scripts run
- **One-off run** — `POST …/run` with `{ "command": "npx prisma migrate deploy" }`
  (public via lacho-api + scoped `run` key, or org key on control)

Same on-disk DB the app uses at runtime (guest loopback). This is **not** a
public lacho-api database door, and it is **not** the same as app-env
`DATABASE_URL` for an external BYO database.

---

## 7. Lifecycle summary

1. **First request after deploy:** wizened plugin + boot app once + open addons → then snapshot on idle.
2. **Warm hits:** reuse instances; no restore.
3. **Idle / pressure:** snapshot memories → drop (~0 RAM).
4. **Cold hit:** instantiate + restore snaps (+ sqlite fd rebind) → serve; **no JS boot**.
5. **kill -9:** DB files + last successful snaps remain; incomplete in-flight writes follow SQLite’s own durability.

---

## 8. What we deliberately do *not* do

- Replay full history into `:memory:` on every wake (quadratic; rejected).
- Lacho-owned SQL string `wal.log` + `checkpoint.bin` fold path (removed).
- Network between guest and addons.
- Treating Wizer as per-app save/restore.
