# Package

One amd64 deb. On a Mac it cross-compiles with Zig. On Linux x86_64 it builds natively.

```bash
./packaging/build --release
# dist/lacho_<version>_amd64.deb
```

On a Mac it also builds `target/release/lacho` for the Mac from the same commit. That is the `lacho` to build apps with on this machine (`lacho deploy --build-here`, and `deploy_folder` in `lacho mcp`). A server takes a package only from a Lacho of its own build (version and commit, `lacho` in `system.status`), so after installing a release that binary still matches it. Restart `lacho mcp` clients after a release, because a running one keeps the binary it started with.

The package installs:

| Path | What |
| --- | --- |
| `/opt/lacho/bin/lacho` | The server |
| `/opt/lacho/bin/lacho-backup` | Archive of `data_dir` |
| `/opt/lacho/addons/` | SQLite, Postgres, Valkey, the builds of each that are linked into an app (`lacho-sqlite.placed.wasm`, `lacho-valkey.placed.wasm`, `lacho-postgres.backends.wasm`), and the Postgres prefixes (`pglite-prefix`, `pglite-own-prefix`) |
| `/opt/lacho/dashboard/` | Dashboard source, built on first start |
| `/etc/lacho/lacho.toml` | Config. Kept on upgrade |
| `/lib/systemd/system/lacho.service` | systemd unit |
| `/var/lib/lacho` | `data_dir` |

```bash
sudo apt install ./lacho_*_amd64.deb
```

Edit `/etc/lacho/lacho.toml` (`public_base`, ACME email, dashboard host), then:

```bash
sudo systemctl enable --now lacho
```

The server links the engines an app uses into the app's own module. It finds the linked builds in `/opt/lacho/addons` (the `addons` folder beside its `bin`), or in the folder `LACHO_TOOLCHAIN` names. The package build stops when one of them is missing from `.toolchain`.

`./packaging/build --release --native` on Linux builds the package for the architecture of the machine it runs on, to try it there.

`./packaging/install-test/run` does that in Docker and checks the result: it installs the package in a clean container, starts the server as its service user, deploys a Rust app that is built on the box and uses Postgres, opens more connections one after another than an app has backends, and measures quick requests while a slow query runs. Run it before a release; the unit suites start a small runtime and never the installed server.

The box needs Node and a Rust toolchain on the service `PATH`. For Rust apps that is `cargo` and `rustc` from rustup with the `rust-src` component and the `wasm32-wasip1-threads` target (`rustup component add rust-src`, `rustup target add wasm32-wasip1-threads`); the server builds an app's standard library from the sources and links it with the target's C library. A deploy says which of the two is missing. `rsync` comes with the package.

Go apps are off until `[builder]` names a Go: `go = true` and `go_bin = "/path/to/go/bin/go"`. A stock Go release works (tested with 1.26.10); the server patches the few runtime files it needs in an overlay at build time and stops with a message when a Go version's files do not look as expected. The dashboard and every app are built there on deploy.

## Build here, run there

A deploy builds the app on the server: Rust apps build their standard library from source, which needs a gigabyte or more of memory for a moment, and about 0.9 GB of disk per Rust app for the build cache. A small server can skip all of that: build on your machine and send the result.

```bash
lacho --url http://127.0.0.1:3001 deploy my-app ./my-app --build-here
```

`--build-here` asks the server for its Lacho version, its CPU and the app's addons, builds the app here exactly as a deploy there would (from a copy of the project), links the engines in, compiles it for the server's CPU, and uploads that package. The server installs it as it is: no Rust, Go or npm is needed there, and nothing is compiled. Over SSH, forward the API port first (`ssh -L 3001:127.0.0.1:3001 server`), or run `lacho mcp` on the server (`ssh server lacho mcp`).

An AI client does the same through `lacho mcp` run on your machine: besides the server's tools it has `deploy_folder` (`app`, `dir`, `build_here`, default true), which builds the folder here and sends it. Point it at the server with a tunnel and the platform key:

```json
{ "command": "lacho", "args": ["--url", "http://127.0.0.1:3001", "mcp"], "env": { "LACHO_TOKEN": "<platform key>" } }
```

with `ssh -N -L 3001:127.0.0.1:3001 server` running. Only the platform key brings compiled code; with an organization key the server compiles the app itself, and needs the build tools for it.

`lacho build ./my-app --addons postgres --target x86_64` makes the package alone (a directory with `lacho-package.json`); `lacho deploy my-app <that directory>` sends it.

- A package runs only on the Lacho that built it: the server refuses one built by another version or commit.
- The compiled code in a package runs as it is, so only the operator's platform key may deploy it. From anyone else the server drops the compiled code and compiles the app itself.
- When the app's addons changed since the build, or the server's engine builds differ, the server links and compiles the app itself.
- Source deploys work as before on a server that has the build tools.

## Rust programs and frameworks

A Rust app can be a normal program: its own `main`, its own tokio runtime, `axum::serve` on a `TcpListener`. Frameworks build apps this way, [Laravel for Rust](https://laravel.com/rust) among them (tested with its starter app, 0.1.4).

- **Settings** come from the app's environment variables (`lacho call env.update ...`), read with `std::env::var`. Laravel needs `APP_KEY` (`base64:` and 32 random bytes), `DB_CONNECTION=postgres` and a `DATABASE_URL`. Any address works, e.g. `postgres://postgres@127.0.0.1/postgres`: the bytes go to the app's Postgres addon.
- **Files the program reads while it runs** (templates, a Vite manifest) ship with the release and go into the app's folder, at the same paths, when it goes live. By default these are `resources/` and `public/`; `"files": ["templates", "config/app.toml"]` in `lacho.json` names others. What the program writes elsewhere (`storage/`, uploads) stays across deploys.
- **One-off commands** run the same program with arguments, e.g. Laravel's migrations: `lacho call runs.create app=my-app command="migrate --force"`. The app pauses while the command runs, so one program at a time has its database files; the run reports the exit code and what the program printed.
- **Crates with C code** (`ring`, `mimalloc`) need clang, `llvm-ar` and a WASI sysroot on the machine that builds: [wasi-sdk](https://github.com/WebAssembly/wasi-sdk) in `/opt/wasi-sdk` has all three. Otherwise set `LACHO_WASI_SYSROOT` and `LACHO_LLVM_BIN` (Homebrew's `llvm` is found by itself), or `[builder] wasi_sysroot` and `llvm_bin` on a server.
- **The frontend** builds with Node before the deploy: run `npm ci && npm run build` so `public/build/` exists, then `lacho deploy my-app . --build-here`.
- **Outbound HTTPS** is the program's own: its TLS library (rustls) encrypts and checks the server's certificate against Mozilla's roots. The host reads only the server name from the TLS ClientHello, applies the app's egress rules to it (egress on, rate, blocked hosts, the platform blocklist; private addresses only through `[egress] allow`), connects, and passes the bytes through. Laravel's HTTP client, S3, SQS and mail APIs go out this way, and so does a Go app's `net/http` with `crypto/tls`. Plain `http://` still goes through the host's fetch.
- **Go apps** get the same: their settings in the environment (`os.Getenv`), shipped files at relative paths (a Go app starts in its folder, `PWD=/data`), one-off runs, and HTTPS. Names resolve inside the app without DNS: the host routes each connection by what it says.

Not there yet:
- **Second processes.** A queue worker (`queue:work`), the scheduler (`schedule:run` from cron) and `shell`/`exec` tasks have nowhere to run: an app is one program serving requests. Use the `database` or `redis` queue with work done in requests, or run the command as a one-off run.
- **WebSockets** (Laravel's Reverb).

## Mail

Sign-in links go by mail through any provider that takes SMTP (Resend, Amazon SES, Postmark, Mailgun, SendGrid, a server of your own):

```toml
[mail]
from = "Lacho <login@example.com>"
smtp = "smtps://smtp.resend.com:465"
username = "resend"
password = "${RESEND_API_KEY}"
```

`smtps://` is TLS from the start (465). `smtp://host:587` upgrades with STARTTLS and refuses a server that cannot. `smtp://host:port?tls=none` is plain, for a mail catcher on the same machine. Without `[mail]` the link is written to the server log, and the dashboard shows it only when `public_base` is `localhost`, `*.localhost` or `*.test`: on any other server, whoever got the link would be signed in.

## Backup

`[backup].dir` is a folder. `[backup.s3]` is an S3-compatible bucket. Set one of them. The package creates `/var/backups/lacho` for the folder.

```bash
lacho backup                 # platform database, TLS material, platform key
lacho backup my-app          # sqlite, postgres, and valkey for that app
lacho backup my-app --addon sqlite
lacho backups my-app
lacho restore my-app 20261020T120000Z
lacho restore my-app 20261020T120000Z --addon sqlite
```

An addon backup flushes that addon first, then copies its directory. Restore replaces the directory and drops memory images, so the next request reads the restored files.

`lacho-backup` is the offline copy of the whole data directory. Stop the service before running it.
