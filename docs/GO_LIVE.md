# Lacho: go live

One server runs Lacho: the edge on :80/:443 with automatic HTTPS, the API on
loopback, the dashboard, and every app with its SQLite, Postgres and Valkey.
Install and configuration: [`PACKAGING.md`](PACKAGING.md). Local hacking:
[`BUILD.md`](BUILD.md).

## Server

| Need | Size |
| --- | --- |
| Linux, Ubuntu 24.04 or 26.04, x86_64 or arm64 | the `.deb` for its CPU (26.04 x86_64: a 1 GB DigitalOcean droplet, 2026-12-03) |
| Memory | 512 MB runs the dashboard and many apps. Lacho itself ~20 MB; each awake Postgres app ~28 MB; an app asleep (after 15 s idle) a few MB; a wake ~20 ms. The dashboard and five Postgres apps ran under a 192 MB cap. |
| Memory for builds on the server | a Rust app's build needs a gigabyte or more for a moment: add 1-2 GB of swap, or build elsewhere (`--build-here`) |
| Disk | ~4 GB for the OS, ~0.2 GB Lacho, ~80 MB per app's data; building on the server adds ~0.7 GB of Rust toolchain and ~0.9 GB of build cache per Rust app |
| Ports | 80 and 443 (TCP), 53 (UDP) for a wildcard certificate |

So 512 MB to 1 GB and 10-20 GB of disk host 15-20 apps when they are built
elsewhere; 1 GB with swap and ~30 GB when the server builds them.

## Steps

1. **Package.** `./packaging/build --release` (a Mac cross-compiles with
   `zig`; `--native` on Linux builds for that machine). Check it with
   `./packaging/install-test/run`.
2. **Install.** `sudo apt install ./lacho_*_<arch>.deb`.
3. **Configure** `/etc/lacho/lacho.toml`: `public_base`, the ACME email,
   the dashboard's `hosts`, `[mail]`, `[backup]`, and `[github_app]` when
   apps deploy from GitHub. `${NAME}` reads the environment.
4. **DNS** (below).
5. **Start.** `sudo systemctl enable --now lacho`. The first start installs
   the dashboard (the package carries it built for its CPU; the server needs
   no Rust) and writes the platform key to `/var/lib/lacho/platform.key`. Open `https://{public_base}`: the first
   account is the server's owner (sign-in by mail).
6. **Deploy apps**: from GitHub, from a folder (`lacho deploy`), or built
   on your machine (`lacho deploy --build-here`, or `deploy_folder` in
   `lacho mcp`): [`PACKAGING.md`](PACKAGING.md).

## DNS

Records at whoever hosts `{public_base}`; Lacho does not log in there.

| Record | Target |
| --- | --- |
| `{public_base}`, `*.{public_base}` | A/AAAA → the server |
| `ns.{public_base}` | A → the server (answers ACME DNS-01) |
| `acme.{public_base}` | NS → `ns.{public_base}` |
| `_acme-challenge.{public_base}` | CNAME → `{slug}.acme.{public_base}` (the platform wildcard; dots in the zone become hyphens: `lacho-dev.acme.lacho.dev`) |
| a custom name | CNAME → `{app_id}.{public_base}` |

UDP 53 must reach Lacho (`[tls.acme.dns].listen`). On Ubuntu,
`systemd-resolved` holds it: set `DNSStubListener=no` in
`/etc/systemd/resolved.conf.d/lacho.conf` (under `[Resolve]`), point
`/etc/resolv.conf` at the upstream list (`ln -sf
/run/systemd/resolve/resolv.conf /etc/resolv.conf`: the default link names
the stub, and the server would lose DNS), and restart it (do not stop the
service).
Apps answer at `https://{app_id}.{public_base}/`. Certificates:
[`TLS-ACME.md`](TLS-ACME.md).

## GitHub

Create a GitHub App: webhook URL `https://api.{public_base}/hooks/github`
with a secret, repository permissions Contents: Read and Metadata: Read,
event `push`. Put its client ID, slug, private key file and webhook secret in
`[github_app]` and restart. Install it on the account or org that owns the
repos, then bind the installation (its id is in the install URL,
`…/installations/<id>`):

```bash
lacho call github.connect org=<org> installation_id=<id>
```

The dashboard then lists repos and branches, and a push to an app's branch
deploys it.

## Mail

`[mail]` with any SMTP provider ([`PACKAGING.md`](PACKAGING.md#mail)).
Without it, sign-in links are only in the server log.

Many clouds block outgoing mail ports (DigitalOcean: 25, 465 and 587), and
sending then times out. Use the provider's other port: Resend takes
`smtps://smtp.resend.com:2465` (or `smtp://smtp.resend.com:2587`).

## Missing

**Release** is what the first release needs. The rest is planned, not
built, and not needed for it.

### Pushing to the browser

- **Streaming replies.** An app's reply is collected whole before it goes out
  (`body: Vec<u8>` in `crates/runtime/src/serve.rs`). Sending it piece by
  piece as the app writes it gives Server-Sent Events, streamed AI answers,
  large downloads and progress updates.
- **Websockets.** The edge drops the `upgrade` header (hop-by-hop list in
  `crates/edge/src/lib.rs`), so a websocket request never becomes one. Pass
  the upgrade through to the app and keep the two-way connection; Axum's
  `WebSocketUpgrade` and Go's websocket libraries should work unchanged.
- **Staying awake.** An open stream or websocket counts as work: the app
  does not go idle or sleep while one is open, and may again when the last
  closes. Later, the edge can hold idle websockets itself and wake the app
  when a message comes in either direction (Cloudflare's "hibernatable
  websockets"), so an app with many quiet connections need not stay in
  memory.

### Postgres

- **`LISTEN` / `NOTIFY`.** Postgres records a notification, but nothing
  delivers it to a backend that sits idle in `LISTEN`: a backend only runs
  while its connection sends something. After a `NOTIFY` commits, the host
  runs the idle listening backends, and their connections receive the
  notification as incoming bytes (tokio-postgres `AsyncMessage::Notification`,
  sqlx `PgListener::recv`). A listening connection keeps its backend.
  `LISTEN` never keeps an app awake: the database is inside the app, so only
  the app's own code can send a `NOTIFY`, and that code runs only while the
  app is awake.
- **`COPY`.** Not tried. The host passes the bytes through without reading
  them, so it is expected to work; a test copies about 100k rows in and out
  with tokio-postgres and sqlx, including one import larger than the wire
  files' limit.
- **Pools and Diesel.** deadpool, bb8 and `diesel-async` with Postgres are
  not tried; they rest on what works (tokio-postgres, Tokio timers). Diesel's
  usual Postgres backend links `libpq` (C), which does not build for the
  app's wasm: apps use `diesel-async`, or `libpq` gets a shim as SQLite's C
  library has.
- **TLS to databases outside Lacho** (Supabase, Neon, RDS): rustls' crypto
  builds for the app's wasm now (with a WASI sysroot and LLVM); the
  connection does not go through yet (see Release).

### Tokio

- **`JoinSet`, `LocalSet`, `spawn_local`** come from Tokio's own scheduler,
  which never runs in an app (the shim has its own). A program that uses
  them is expected to hang. Run them on the shim's scheduler. Do this before
  the pool tests above: pools are the kind of library that uses them.

### Release

- The amd64 package runs on a real x86_64 machine (DigitalOcean, Ubuntu
  26.04, 1 vCPU, 1 GB, 2026-12-03): installed, started, dashboard and a
  Laravel app with Postgres deployed with `--build-here`. Found and fixed
  there: the service could not bind ports below 1024 as `lacho`, the
  dashboard shipped as source (a server without Rust never started), a
  failed system-app deploy stopped the server (a restart loop), and `lacho`
  was not on `PATH`.
- Outbound TLS has no per-app cap on open connections or bytes: each costs
  the server two threads. Cap them before strangers deploy apps.
- TLS to Postgres outside Lacho (Supabase, Neon, RDS) still fails: Postgres
  starts TLS with an SSLRequest, not a ClientHello, and the passthrough
  does not detect it.
- A real test server with the real domain: automatic HTTPS (ACME), DNS,
  a GitHub App with deploy on push, mail through a real provider, sign-up,
  a Postgres app, backup and restore, a restart with apps asleep.
- A load test over hours: many apps, memory over time, wakes under load.
- A security review of what faces the internet: sign-in, the API, the
  GitHub webhook, app isolation, outgoing network rules.
- Apps built by an older Lacho in a format this one does not load are
  rebuilt at start only when they are system apps (the dashboard); any other
  has to be deployed again by hand.
- `a_go_file_walk_does_not_park_per_stat` failed once in a full Linux run
  (73 ms, limit 20 ms) and passed 8 of 8 alone; cause not found.
- `sqlx_reaches_the_postgres_addon` failed once in a full Mac builder run,
  at eight queries at once beside a slow query; passed alone and in two
  full runs after; cause not found.
- The dashboard has no page that finishes a GitHub App install: after the
  install, bind it with `lacho call github.connect` (see GitHub below).
- `lacho mcp --ssh <host>`: open the tunnel itself instead of a separate
  `ssh -L`.
- Memory per awake Postgres app (~28 MB): Postgres writes zeros over its
  16 MB `shared_buffers`, which makes those pages take RAM; a smaller cache
  by default and no zeroing could bring an app to ~10-15 MB.
- A Rust app's build cache (~0.9 GB each) stays on the server; with builds
  done elsewhere (`--build-here`) there is none.

