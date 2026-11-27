# Lacho — Go live (single-box operator runbook)

> The runbook below the line describes the older setup in three parts (host, control, edge).
> Lacho is one binary now: [`PACKAGING.md`](PACKAGING.md) has the install, `[mail]` and backups.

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
- **TLS to databases outside Lacho** (Supabase, Neon, RDS): not tried;
  rustls' crypto is C and assembly that has to build for the app's wasm.

### Tokio

- **`JoinSet`, `LocalSet`, `spawn_local`** come from Tokio's own scheduler,
  which never runs in an app (the shim has its own). A program that uses
  them is expected to hang. Run them on the shim's scheduler. Do this before
  the pool tests above: pools are the kind of library that uses them.

### Release

- Merge `guest-io-yield` into `main`.
- Build the amd64 package (`./packaging/build --release` needs `zig` on a
  Mac, or a Linux x86_64 machine) and run `./packaging/install-test/run` on
  it.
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
- Rewrite the runbook below for the one-binary setup.

---


Bring up **host + edge + control**, then deploy the first-party `**api` + `dashboard` apps from GitHub**
onto the same host. That is go-live — not sidecar Node processes. Local hacking:
`[BUILD.md](BUILD.md)`. Planes: `[ARCHITECTURE.md](ARCHITECTURE.md)` §10.

```text
Public DNS / lacho-edge :80/:443
        │
        ├─ {app_id}.{public_base}  → edge → lacho-host (tenant apps)
        ├─ api.{public_base}       → lacho-host platform app `api`
        └─ dashboard.{public_base} → lacho-host platform app `dashboard`

Private (loopback / VPC only):
  lacho-control :3001
  lacho-host    :8080
  lacho-edge    :9090 (health; public is :80/:443)
```

**Control stays private.** Public surface is the first-party `api` app (scoped keys /
GitHub webhooks). Dashboard runs as the first-party `dashboard` app and reaches
control via host `egress.allow_control`.

Go-live = platform binaries + first-party `api`/`dashboard` via control REST. No
separate Node/Nuxt processes in production.

---

## 1. Prerequisites


| Need                                        | Notes                                                                   |
| ------------------------------------------- | ----------------------------------------------------------------------- |
| Linux x86_64 box (Ubuntu 24.04 recommended) | Installation target for the amd64 debs                                  |
| Public IP + DNS zone                        | `public_base = "lacho.dev"`                                             |
| Wildcard or per-app A/AAAA                  | `{app_id}.{public_base}` → this box                                     |
| Ports **80** and **443**                    | `lacho-edge` owns them (ACME + HTTPS)                                   |
| Edge                                        | Pingora in `lacho-edge`; Static Web Server ships in the edge deb        |
| GitHub App                                  | **Required** — all deploys (including api/dashboard) clone from GitHub  |


---

## 2. Install platform binaries

Cross-build each plane’s Linux amd64 deb on the Mac (`[PACKAGING.md](PACKAGING.md)`):

```bash
(cd host && ./build --release)
(cd control && ./build --release)
(cd edge && ./build --release)
```

Copy `{host,control,edge}/dist/*.deb` to the Ubuntu box, then:

```bash
sudo apt install ./lacho-host_*.deb ./lacho-control_*.deb ./lacho-edge_*.deb
```

That is the complete platform install. The host deb ships `runtimes/javy.wasm`; the
control deb ships Javy, fnm, and the JS compiler bundle; the edge deb ships
`lacho-edge` and Static Web Server under `/opt/lacho/bin`. Default Node is Ubuntu
`nodejs` and `npm` (pulled in as package dependencies; Debian splits them). An app's `package.json`
`engines.node` selects a major (including npm `||` / `>=` / `<` ranges such as
Formbricks: OS Node if it already fits, otherwise the newest listed major);
fnm installs that version. Do not rewrite the app's `engines.node`. `.nvmrc` is
ignored. `build-essential` and `python3` come in with the control deb so native
addons can compile during `npm` install. Do not copy source files or run
`npm ci` on the server.

The deb only guarantees **npm**. Deploys pick the package manager from the app
lockfile. If that binary is missing, install it on the box as **root** so it is
on the control unit PATH (`/opt/lacho/bin:/usr/local/bin:/usr/bin`). The `lacho`
user cannot write those directories.

| Lockfile | Binary | Install (root) |
|---|---|---|
| `package-lock.json` (or none) | `npm` | apt Depends (already installed) |
| `pnpm-lock.yaml` | `pnpm` | `sudo npm install -g pnpm` |
| `yarn.lock` | `yarn` | `sudo npm install -g yarn` |
| `bun.lock` / `bun.lockb` | `bun` | see below |

Yarn:

```bash
sudo npm install -g yarn
```

Bun (official binary; do not use an npm `bun` package). Install as your admin
user, then put `bun` on the unit PATH:

```bash
curl -fsSL https://bun.sh/install | bash
sudo install -m755 "$HOME/.bun/bin/bun" /usr/local/bin/bun
command -v bun && bun --version
```

Then redeploy the app. A control restart is not required.

---

## 3. Secrets checklist (generate once, keep offline)

Generate and store these yourself (password manager). Control does **not** mint
or print platform keys. Manual single-box setup is fine; no Ansible required.


| Secret                    | Where                                                                        | How                                                                         |
| ------------------------- | ---------------------------------------------------------------------------- | --------------------------------------------------------------------------- |
| Orch token                | `${LACHO_ORCH_TOKEN}` in all three service TOMLs                             | Same value in `host.env`, `control.env`, and `edge.env`                     |
| API key HMAC              | control `api_key_secret = "${LACHO_API_KEY_SECRET}"` + `api` app env         | Identical                                                                   |
| Platform key              | `LACHO_PLATFORM_KEY` in `control.env`                                        | You generate (≥16 chars); not an org token; used for provision + reserved apps |
| Better Auth               | dashboard app env `BETTER_AUTH_SECRET`, `DASHBOARD_TOKEN_KEY`                | Set via `PUT …/apps/dashboard/env` (§8)                                     |
| GitHub App private key    | control `[github_app].private_key_path`                                      | File `/opt/lacho/config/github-app.pem`; see §5 and §7                      |
| GitHub App webhook secret | control `[github_app].webhook_secret = "${LACHO_GITHUB_APP_WEBHOOK_SECRET}"` | `control.env`; see §7                                                       |
| ACME email                | control `[tls.acme].email`                                                   | Real mailbox                                                                |


```bash
# example generators (save the values — they are not printed by control)
openssl rand -hex 16   # → wrap as lacho_platform_<hex> for platform org key
openssl rand -hex 32   # orch / api_key_secret / Better Auth, etc.
```

**Rotate platform key:** put the new value in `control.env` as `LACHO_PLATFORM_KEY` and restart control.

Service TOMLs define the complete configuration schema. Secret string values use
strict `${NAME}` references resolved from the service process environment.
Missing references stop startup; `$${NAME}` produces a literal `${NAME}`.

Control automatically generates an independent environment-encryption key for
each app and stores it with that app’s database metadata. There is no global
host environment key to configure.

The old global-key database/app data is intentionally unsupported. An alpha
installation using that format must recreate the control database and host app
data before starting these versions.

---

## 4. Configure services

Edit `/opt/lacho/config/{host,control,edge}.toml` after install.

### Control (`control.toml`)

```toml
listen = "127.0.0.1:3001"
database = "sqlite:/opt/lacho/control/lacho.db?mode=rwc"
deploy_artifacts = "/opt/lacho/artifacts"
public_base = "lacho.dev"
public_url_scheme = "https"
control_access = ["api", "dashboard"]
api_key_secret = "${LACHO_API_KEY_SECRET}"

[runtime.javy]
compiler = "/opt/lacho/control/js"
binary = "/opt/lacho/control/js/javy"
engine = "/opt/lacho/runtimes/javy.wasm"

[orch]
shared_token = "${LACHO_ORCH_TOKEN}"

[build]
fnm = "/opt/lacho/bin/fnm"
fnm_dir = "/opt/lacho/control/fnm"
pkg_cache = "/opt/lacho/control/cache/build/pkg"

[github_app]
client_id = "Iv23li2eCxS8Y1kRfu9K"
private_key_path = "/opt/lacho/config/github-app.pem"
webhook_secret = "${LACHO_GITHUB_APP_WEBHOOK_SECRET}"
slug = "lacho-dev"

[tls]
mode = "acme"

[tls.acme]
directory = "letsencrypt-staging"
email = "you@example.com"
agree_tos = true
account_credentials = "/opt/lacho/control/acme-account.json"

[tls.acme.dns]
listen = "0.0.0.0:53"
```

Control answers TXT on `acme.{public_base}` (UDP/53). No DNS-vendor API. Whoever already hosts `{public_base}` only needs the one-time records in §6.

`control_access` is only an operator allowlist. It does not create apps.

### Host (`host.toml`)

- `listen = "127.0.0.1:8080"` (private)
- `public_base = "lacho.dev"` (must match control; `{app_id}.{public_base}` vs custom hosts)
- `data_root = "/opt/lacho/data"` (guest app data; back up this volume)
- `deploy_artifacts = "/opt/lacho/artifacts"` (must match control; control creates this dir on start)
- `[runtime.javy].engine = "/opt/lacho/runtimes/javy.wasm"`
- `[addons]` configured paths:
  - `sqlite = "/opt/lacho/addons/lacho-sqlite.wasm"`
  - `postgres = "/opt/lacho/addons/lacho-postgres.wasm"`
  - `valkey = "/opt/lacho/addons/lacho-valkey.wasm"`
- `[host.orch]` `control_url` + `token = "${LACHO_ORCH_TOKEN}"`
- `[host.orch]` `host_id = "local"` (required; this connection registers the host)
- `[host.egress] control_url = "http://127.0.0.1:3001"` (for `allow_control` apps)
- `[host.egress] blocked_hosts` includes `lacho.dev`; extras via `additional_block = "${LACHO_ADDITIONAL_BLOCK}"`

Use a stable unique `host_id` per machine. Current alpha placement intentionally
requires exactly one registered host; multi-host scheduling is not implemented.

### Edge (`edge.toml`)

- `control_url = "http://127.0.0.1:3001"`
- `[orch].token = "${LACHO_ORCH_TOKEN}"`
- `listen` — health + ACME HTTP-01 bind (`127.0.0.1:9090`)
- `http_listen` / `https_listen` — Pingora public door (production `:80` / `:443`)
- `http_https_redirect` — production `true` (non-ACME HTTP → HTTPS)
- `state_dir` writable (TLS PEMs land here; Pingora SNI reads them)

Public `:80` serves ACME `/.well-known/acme-challenge/` in-process, then
redirects other HTTP to HTTPS. `:443` uses the live cert index (platform
wildcard + per-host custom certs; not a single `server.crt`). Static prefixes
go to the local HTTP server on `127.0.0.1:9999`.

The edge deb also ships `/opt/lacho/config/static-web-server.toml`. Static Web
Server serves assets written by control under `/opt/lacho/cdn`. Control creates
Brotli and gzip sidecars at deploy time; the server selects them using the
client's `Accept-Encoding` and compresses dynamically only as a fallback.

---

## 5. Start order (platform)

```text
1. Run the control database migrations once
2. Seed the platform org/key once
3. Start lacho-host, lacho-edge, lacho-static-web-server, and lacho-control
4. §7 GitHub App install → §8 create/deploy api/dashboard through the API
```

```bash
# This is the only command that creates or migrates the database.
sudo -u lacho /opt/lacho/bin/lacho-control migrate \
  --config /opt/lacho/config/control.toml

sudo tee /opt/lacho/config/host.env >/dev/null <<'EOF'
LACHO_ORCH_TOKEN=REPLACE_ME
LACHO_ADDITIONAL_BLOCK=95.217.225.56
EOF

# GitHub App → Private keys → Generate → install the downloaded .pem.
sudo install -o root -g lacho -m 640 /path/to/lacho-dev.private-key.pem \
  /opt/lacho/config/github-app.pem

sudo tee /opt/lacho/config/control.env >/dev/null <<'EOF'
LACHO_ORCH_TOKEN=REPLACE_ME
LACHO_API_KEY_SECRET=REPLACE_ME
LACHO_GITHUB_APP_WEBHOOK_SECRET=REPLACE_ME
LACHO_PLATFORM_KEY=lacho_platform_REPLACE_ME
EOF

sudo tee /opt/lacho/config/edge.env >/dev/null <<'EOF'
LACHO_ORCH_TOKEN=REPLACE_ME
EOF

sudo chown root:lacho /opt/lacho/config/{host,control,edge}.env
sudo chmod 640 /opt/lacho/config/{host,control,edge}.env

sudo systemctl enable --now lacho-host
sudo systemctl enable --now lacho-edge
sudo systemctl enable --now lacho-static-web-server
sudo systemctl enable --now lacho-control
journalctl -u lacho-control -n 20
# expect: orch host registered id=local
# expect: GitHub App: configured
```

Normal `lacho-control` startup fails if the database is missing or has pending
migrations. It never creates the schema, registers a fake host, or creates apps.
The units do not automatically restart failed processes; inspect the journal and
restart explicitly after correcting the cause.
Verify platform, then §7–§8:

```bash
systemctl is-active lacho-host lacho-control lacho-edge \
  lacho-static-web-server

curl -s http://127.0.0.1:8080/health   # lacho-host
curl -s http://127.0.0.1:3001/health   # lacho-control
curl -s http://127.0.0.1:9090/health   # lacho-edge
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:9999/   # static (404 is fine)
```

---

## 6. DNS

Whoever already hosts `{public_base}` (registrar / existing nameservers). Paste records; Lacho never logs into that account.


| Record                                | Target                                                                |
| ------------------------------------- | --------------------------------------------------------------------- |
| `*.{public_base}` or each `{app_id}`  | A/AAAA → box                                                          |
| `{public_base}` / `www.{public_base}` | A/AAAA → box (HTTP-01 for the platform apex + www)                    |
| Custom exact names                    | CNAME → `{app_id}.{public_base}`                                      |
| Custom apex                           | ALIAS / flatten → `{app_id}.{public_base}`                            |
| `ns.{public_base}`                    | A → box (ACME DNS-01 nameserver)                                      |
| `acme.{public_base}`                  | NS → `ns.{public_base}`                                               |
| `_acme-challenge.{public_base}`       | CNAME → `{slug}.acme.{public_base}` (platform `*.{public_base}` only) |


Example for `public_base = "lacho.dev"` (dots in the zone become hyphens in the slug):

```text
ns.lacho.dev.                  A     <box public IP>
acme.lacho.dev.                NS    ns.lacho.dev.
_acme-challenge.lacho.dev.     CNAME lacho-dev.acme.lacho.dev.
```

UDP **53** must reach control (`[tls.acme.dns].listen`). Check who owns it:

```bash
ss -ulnp | grep ':53'
# conflict: systemd-resolved (often 127.0.0.53:53) — that still blocks 0.0.0.0:53
```

Do **not** stop `systemd-resolved` wholesale (the box loses DNS). Turn off only the stub listener, then restart control:

```bash
# /etc/systemd/resolved.conf
# DNSStubListener=no
sudo systemctl restart systemd-resolved
ss -ulnp | grep ':53'   # should show lacho-control after it starts
```

Customer `*.pattern` extra record is shown in the dashboard (`_acme-challenge.{pattern}` CNAME → `{label}.acme.{public_base}`). Exact custom names do not need an ACME record.

App default URL: `https://{app_id}.{public_base}/`.

TLS details and staging→prod CA: `[TLS-ACME.md](TLS-ACME.md)`.

---

## 7. GitHub App (before first deploy)

Deploys are from GitHub (installation token). Create the App once:


| Setting                                        | Value                                                             |
| ---------------------------------------------- | ----------------------------------------------------------------- |
| Webhook URL                                    | `https://api.lacho.dev/v1/webhooks/github`                        |
| Webhook secret                                 | → `LACHO_GITHUB_APP_WEBHOOK_SECRET`                               |
| Redirect URI                                   | `https://dashboard.lacho.dev/api/auth/callback/github`            |
| Setup URL                                      | `https://dashboard.lacho.dev/api/github/callback` (tenants later) |
| Request user authorization during installation | off                                                               |
| Repository permissions                         | Contents: Read, Metadata: Read                                    |
| Account permissions                            | Email addresses: Read-only                                        |
| Events                                         | `push`                                                            |


GitHub sends installation lifecycle webhooks to GitHub Apps automatically; they
are not selected in the event list. On `installation.deleted`, Lacho clears only
the org's GitHub installation binding. Existing apps, data, domains, secrets,
and deploy history remain intact; reconnect the App to deploy from GitHub again.

Set the Client ID and slug directly in `[github_app]`. Set `private_key_path` to
the downloaded PEM (`/opt/lacho/config/github-app.pem`). The webhook secret
still comes from `control.env`. Restart control after changing them.

Install the App on the GitHub account/org that owns your Lacho repo. Copy the
**installation id** from the install URL
(`…/settings/installations/<id>`). First-party platform setup uses that id via REST
(dashboard is not live yet).

Dashboard login uses the **same** GitHub App (user OAuth: `read:user` +
`user:email`). Generate a **Client secret** on Lacho Dev and put Client ID +
secret in dashboard **app env** in §8. Do not create a second OAuth App.
Install (repo access) and user login stay separate GitHub grants.

---

## 8. First-party `api` + `dashboard` (REST + GitHub)

`LACHO_PLATFORM_KEY` is not an org token (`/v1/me` returns `role=platform`).
Provision an org, create `api` and `dashboard` with the platform Bearer (reserved
ids), then use that org’s token for everything else. Reach `:3001` from the box
or an SSH tunnel.

```bash
export CONTROL=http://127.0.0.1:3001
export PLATFORM="$LACHO_PLATFORM_KEY"
export PROVISION=$(curl -s -X POST "$CONTROL/v1/provision" \
  -H "Authorization: Bearer $PLATFORM" \
  -H 'Content-Type: application/json' \
  -d '{"name":"lacho","token_name":"operator"}')
export ORG_ID=$(echo "$PROVISION" | jq -r .org.id)
export TOKEN=$(echo "$PROVISION" | jq -r .token)
export REPO=lachodev/engine    # GitHub owner/name
export INSTALLATION_ID=154415877
```

**1. Create the first-party apps**

```bash
curl -s -X POST "$CONTROL/v1/orgs/$ORG_ID/apps" \
  -H "Authorization: Bearer $PLATFORM" \
  -H 'Content-Type: application/json' \
  -d '{"app_id":"api","name":"lacho-api"}'

curl -s -X POST "$CONTROL/v1/orgs/$ORG_ID/apps" \
  -H "Authorization: Bearer $PLATFORM" \
  -H 'Content-Type: application/json' \
  -d '{"app_id":"dashboard","name":"lacho-dashboard"}'
```

**2. Bind GitHub App installation to the platform org**

```bash
curl -s -X PUT "$CONTROL/v1/orgs/$ORG_ID/github" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d "{\"installation_id\": $INSTALLATION_ID}"

# The PUT succeeds with HTTP 204 and no response body. Verify the binding:
curl -s "$CONTROL/v1/orgs/$ORG_ID/github" \
  -H "Authorization: Bearer $TOKEN" | jq
# expect: mode="app", installation_id=$INSTALLATION_ID, app_configured=true
```

**3. Attach sqlite on dashboard**

```bash
curl -s -X POST "$CONTROL/v1/orgs/$ORG_ID/apps/dashboard/addons" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"kind":"sqlite"}'
```

**4. Env (per-app encrypted host `env.json`)**

Generate and save two independent dashboard secrets:

```bash
export BETTER_AUTH_SECRET=$(openssl rand -hex 32)
export DASHBOARD_TOKEN_KEY=$(openssl rand -hex 32)
```

Dashboard login uses the same **Lacho Dev** GitHub App. On the App settings
page, generate a **Client secret**. Client ID is already known:

```bash
export GITHUB_CLIENT_ID=Iv23li2eCxS8Y1kRfu9K
export GITHUB_CLIENT_SECRET=REPLACE_WITH_LACHO_DEV_CLIENT_SECRET
```

Redirect URI on that App must be
`https://dashboard.lacho.dev/api/auth/callback/github`. Leave **Request user
authorization during installation** off.

Dashboard provision still reads `LACHO_PLATFORM_ORG_KEY`; that string must
equal control `LACHO_PLATFORM_KEY`.

```bash
curl -s -X PUT "$CONTROL/v1/orgs/$ORG_ID/apps/dashboard/env" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d "{
    \"BETTER_AUTH_SECRET\":\"$BETTER_AUTH_SECRET\",
    \"BETTER_AUTH_URL\":\"https://dashboard.lacho.dev\",
    \"DASHBOARD_TOKEN_KEY\":\"$DASHBOARD_TOKEN_KEY\",
    \"LACHO_CONTROL_URL\":\"http://127.0.0.1:3001\",
    \"LACHO_PLATFORM_ORG_KEY\":\"$LACHO_PLATFORM_ORG_KEY\",
    \"LACHO_API_PUBLIC_URL\":\"https://api.lacho.dev\",
    \"AUTH_MAGIC_LINK\":\"false\",
    \"GITHUB_CLIENT_ID\":\"$GITHUB_CLIENT_ID\",
    \"GITHUB_CLIENT_SECRET\":\"$GITHUB_CLIENT_SECRET\"
  }"

curl -s -X PUT "$CONTROL/v1/orgs/$ORG_ID/apps/api/env" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{
    "LACHO_CONTROL_URL":"http://127.0.0.1:3001",
    "LACHO_API_KEY_SECRET":"…same as control api_key_secret…"
  }'
```

**5. Link git + deploy from GitHub** (no local `path`)

```bash
curl -s -X PUT "$CONTROL/v1/orgs/$ORG_ID/apps/api/git" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d "{\"provider\":\"github\",\"repo\":\"$REPO\",\"branch\":\"main\",\"root\":\"apps/api\",\"autodeploy\":true}"

curl -s -X PUT "$CONTROL/v1/orgs/$ORG_ID/apps/dashboard/git" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d "{\"provider\":\"github\",\"repo\":\"$REPO\",\"branch\":\"main\",\"root\":\"apps/dashboard\",\"autodeploy\":true}"

# trigger build/clone (empty body = use linked git)
curl -s -X POST "$CONTROL/v1/orgs/$ORG_ID/apps/api/deploy" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{}'
curl -s -X POST "$CONTROL/v1/orgs/$ORG_ID/apps/dashboard/deploy" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{}'
# poll GET $CONTROL/v1/orgs/$ORG_ID/deploys/$DEPLOY_ID until live
```

Deploy **api first** if you care about webhooks immediately; first ship is always
REST-triggered. Later pushes use the App webhook → `api` → control.

**6. Check**

```text
https://api.lacho.dev/health
https://dashboard.lacho.dev/
```

**7. Migrate dashboard schema** (during deploy build)

Attach the sqlite addon and deploy; the build job receives a private
`DATABASE_URL` via `[addon_gw].listen_http`. Do not paste a public api migrate
URL — lacho-api is not a database door.

---

## 9. Smoke (after dashboard is live)

Sign up in the dashboard (uses the platform org key inside the wasm env). Create a
tenant app, install the GitHub App for that org, link a repo, push or deploy.

Optional API check from the box (private control):

```bash
curl -s -X POST http://127.0.0.1:3001/v1/provision \
  -H "Authorization: Bearer $LACHO_PLATFORM_ORG_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"name":"acme","token_name":"cli"}'
```

---

## 10. Failure checklist


| Symptom                      | Check                                                                                    |
| ---------------------------- | ---------------------------------------------------------------------------------------- |
| Control exits at start       | Run `lacho-control migrate`; normal startup will not create or migrate SQLite            |
| Control refuses to start     | Confirm `LACHO_PLATFORM_KEY` is set in `control.env` and at least 16 characters          |
| Edge has no routes           | Orch token match? Edge connected to control? Check control/edge orch logs.               |
| Deploy stuck `building`      | `[runtime.javy]`, disk, control logs                                                     |
| App 502 / empty              | Host `data_root` (`/opt/lacho/data`), deploy `live`, edge upstream `:8080`               |
| Invalid origin (auth)        | Dashboard `BETTER_AUTH_URL` / trusted origins match public URL **in the running app**    |
| Migrate / build cannot reach SQL | `[addon_gw]` listens on loopback; Docker builds use `host.docker.internal` |
| GitHub clone/deploy fails    | Installation bound (§8.1)? App has Contents: Read? Repo/root correct?                    |
| GitHub webhook 401           | App webhook secret on control; traffic hits public `**api**` app, not control            |
| ACME fail                    | Port 80 public, edge ACME route, staging directory first — `[TLS-ACME.md](TLS-ACME.md)`  |
| `allow_control` fetch denied | App in `control_access`; host `[host.egress] control_url` set                            |


---

## 11. Hardening notes (alpha)

- Host `/v1/control/*` is unauthenticated — keep host bind on loopback / private net only.
- Control must not be on the public internet.
- Single box — no HA / multi-region yet (`[ROADMAP.md](ROADMAP.md)`).
- Prefer Let’s Encrypt **staging** until HTTP-01 works, then switch CA.

---

## Related package docs


| Package     | README                                                    |
| ----------- | --------------------------------------------------------- |
| Control     | `[control/README.md](../control/README.md)`               |
| Host        | `[host/README.md](../host/README.md)`                     |
| Edge        | `[edge/README.md](../edge/README.md)`                     |
| API         | `[apps/api/README.md](../apps/api/README.md)`             |
| Dashboard   | `[apps/dashboard/README.md](../apps/dashboard/README.md)` |
| JS compiler | `[runtime/js/README.md](../runtime/js/README.md)`         |
| Packaging   | `[PACKAGING.md](PACKAGING.md)`                            |


