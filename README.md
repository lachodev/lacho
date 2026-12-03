# Lacho

**Self-hosted app platform in one binary.** Lacho runs your web apps as WebAssembly, gives each one its own SQLite, Postgres and Valkey, and puts them behind an HTTPS edge with a dashboard and an API. Idle apps sleep on disk and wake on the next request.

Rust and Go apps, and the frontends they serve, are built into one WebAssembly module per app. The databases run inside the app's own sandbox, not as separate servers. That keeps an idle app at no RAM and no CPU, and puts thousands of apps on one small machine.

> **Status: early.** Lacho runs [lacho.dev](https://lacho.dev) on a 1 vCPU / 1 GB server, and its test suites cover what is listed below. It has not had a security review or a long load test yet. Don't run untrusted people's code on it yet. Known gaps: [`docs/GO_LIVE.md`](docs/GO_LIVE.md#missing).

## What you get

- **One binary**: the public edge (built on [Pingora](https://github.com/cloudflare/pingora)), the API, the dashboard and the app runtime ([Wasmtime](https://wasmtime.dev)). It keeps its own state in one SQLite file.
- **Apps that sleep**: an idle app is saved to disk and resumes from that image on the next request.
- **Databases per app**: SQLite, Postgres (real Postgres 17 compiled to WebAssembly, from [PGlite](https://github.com/electric-sql/pglite)) and Valkey (Redis-compatible). Rust apps use them through their usual drivers (`sqlx`, `tokio-postgres`, `rusqlite`), with no network hop and no database server to run.
- **Real programs**: an axum or Go `net/http` server runs as it is. Concurrent requests stay in flight: a query, a fetch or a sleep doesn't block the others.
- **HTTPS by default**: Let's Encrypt for the platform domain (with a wildcard through DNS-01) and for custom domains.
- **Outbound rules**: apps reach the internet only through egress rules (allow lists, blocklists, SSRF protection). The app speaks TLS itself; Lacho passes the encrypted bytes through.
- **Deploy your way**: from GitHub on push (GitHub App), from a folder (`lacho deploy`), or built on your machine with `--build-here`, so the server needs no compilers.
- **AI-ready API**: every operation is in the CLI (`lacho call`) and in an MCP server (`lacho mcp`), so an AI client can create, deploy and inspect apps.
- **Backups**: per app and per database, to a folder or an S3-compatible bucket.

## Apps

**A Rust program**: a normal `main.rs` serving with `axum::serve`. Frameworks built on it (such as Laravel for Rust) work too. See [`docs/PACKAGING.md`](docs/PACKAGING.md#rust-programs-and-frameworks).

```rust
use axum::{routing::get, Router};

#[tokio::main]
async fn main() {
    let app = Router::new().route("/", get(|| async { "Hello from Lacho" }));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
```

**A Rust app on the SDK**: an axum `Router` exported with `lacho_sdk::app!`. The SDK also has helpers for files, fetch and the databases. It isn't on crates.io yet; use it from this repository (`lacho-sdk = { git = "https://github.com/lachodev/lacho" }`).

```rust
use axum::{routing::get, Router};

fn router() -> Router {
    Router::new().route("/", get(|| async { "Hello from Lacho" }))
}

lacho_sdk::app!(router);
```

**A Go app**: a `go.mod` module with a standard `net/http` server.

```go
package main

import "net/http"

func main() {
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		w.Write([]byte("Hello from Lacho"))
	})
	http.ListenAndServe(":8080", nil)
}
```

**A frontend** (`index.html`, `package.json`, React or plain TypeScript): Lacho bundles it itself, with [Rolldown](https://rolldown.rs) and [Lightning CSS](https://lightningcss.dev), and the edge serves it with compression and caching. A frontend can sit beside a Rust or Go server in the same app. Optional settings go in `lacho.json` at the project root.

Every app answers at `https://{app}.{public_base}`. Custom domains are a CNAME to that name.

## Run a server

On Debian or Ubuntu (amd64), install the package:

```bash
./packaging/build --release
sudo apt install ./dist/lacho_*_amd64.deb
```

Edit `/etc/lacho/lacho.toml` (your domain, the Let's Encrypt email, mail), then start it:

```bash
sudo systemctl enable --now lacho
```

The first start creates the platform key, deploys the dashboard and opens a setup screen; that first account owns the server. Sign-in is by emailed link. Server sizes, DNS records, the GitHub App and mail: [`docs/GO_LIVE.md`](docs/GO_LIVE.md). What the package installs, and backups: [`docs/PACKAGING.md`](docs/PACKAGING.md).

## Deploy

```bash
# On the server, or with --url and --token from anywhere
lacho call apps.create org=acme name=shop addons:='[{"kind":"postgres"}]'
lacho deploy shop ./shop               # the server builds it
lacho deploy shop ./shop --build-here  # your machine builds it; the server only installs it
lacho logs shop
```

`--build-here` asks the server for its version, CPU and the app's databases, builds the same package a server-side deploy would, and uploads it. A small server then needs no Rust, Go or Node.

Other commands: `lacho ops` lists every API operation, `lacho call <op> key=value` runs one, `lacho build` packs an app without deploying it, and `lacho backup` / `lacho restore` handle backups. `lacho mcp` speaks MCP over stdio for AI clients; its `deploy_folder` tool deploys a folder from your machine.

## Develop Lacho

The Rust toolchain is pinned in [`rust-toolchain.toml`](rust-toolchain.toml) (with the `wasm32-wasip1` and `wasm32-wasip1-threads` targets). The database engines are built once into `.toolchain/` ([`addons/README.md`](addons/README.md)). Then:

```bash
cargo run -p lacho      # reads ./lacho.toml: dashboard at http://localhost:8080, API at http://127.0.0.1:3001
```

Apps answer at `http://{app}.localhost:8080`. Locally the sign-in link appears on the page; no mail setup is needed.

Tests are run per crate:

```bash
cargo test -p lacho-runtime   # runtime, guests and databases (the longest suite)
cargo test -p lacho-core      # API, deploys, certificates
cargo test -p lacho           # the binary
cargo test -p lacho-builder   # Rust app builds
cargo test -p lacho-go --test serve
```

## Repository

```
bin/         the lacho binary (CLI and server)
crates/      runtime, edge, core (API, deploys, certificates), config
runtime/     builders for Rust, Go and frontends
sdk/         the Rust guest SDK
addons/      SQLite, Postgres and Valkey compiled to WebAssembly
dashboard/   the dashboard, itself a Lacho app
packaging/   the Debian package and systemd unit
test/        sample apps used by the tests
docs/        design and operations docs
```

Further reading: [`ARCHITECTURE.md`](docs/ARCHITECTURE.md) (why WebAssembly and how apps sleep), [`STATE_MODEL.md`](docs/STATE_MODEL.md) (how app state is saved), [`TLS-ACME.md`](docs/TLS-ACME.md) (certificates), [`BENCHMARKS.md`](docs/BENCHMARKS.md) (density measurements).

## Contributing

Issues and pull requests are welcome. For a larger change, please open an issue first so we can agree on the approach. Run the test suites for the crates you touch before sending a pull request.

To report a security problem, please don't open a public issue: use **Report a vulnerability** on the repository's Security tab.

## License

[Apache License 2.0](LICENSE).
