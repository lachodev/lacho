# Lacho

Lacho runs apps, the public edge, the API, and the dashboard from one binary.

An app is a WebAssembly guest. A Rust app uses the SDK and [axum](https://github.com/tokio-rs/axum). A Go app is a `go.mod` module. The edge sends `https://{app}.{public_base}` to that guest. Concurrent requests stay in flight: a wait on a file, a query, a fetch, or a sleep leaves the others running. SQLite, Postgres, and Valkey run beside the app as addons. The dashboard is itself an app, deployed from `dashboard/` on first start.

GitHub is optional. Create an app and deploy a directory, or link a repository and deploy on push.

## Run

The Rust toolchain is pinned in `rust-toolchain.toml` (beta, targets `wasm32-wasip1` and `wasm32-wasip1-threads`). Set `[builder] go = true` to compile Go apps with the `go` binary on `PATH`.

```bash
cargo run -p lacho -- serve
```

`lacho.toml` in the working directory is the configuration. `${NAME}` in any string reads the environment. The first start writes a platform key to `{data_dir}/platform.key`, deploys the dashboard, and opens a setup screen. That account is the server user. Sign-in is a magic link.

With the sample `lacho.toml`, the dashboard is at <http://localhost:8080> and the API is at <http://127.0.0.1:3001>.

```bash
lacho --help
lacho migrate
lacho check
lacho ops
lacho call apps.list org=acme
lacho deploy my-app ./my-app
lacho logs my-app
lacho mcp
```

`lacho mcp` reads JSON-RPC on stdin and forwards it to `POST /v1/mcp`. The caller sends `Authorization: Bearer` with the platform key, a session, or an organization API key.

## Layout

```
bin/            lacho binary
crates/         runtime, edge, control plane
runtime/        Rust and Go compilers
sdk/            guest SDK
dashboard/      dashboard app
addons/         sqlite, postgres, and valkey
test/           end-to-end fixtures
```

## License

[Apache License 2.0](LICENSE).
