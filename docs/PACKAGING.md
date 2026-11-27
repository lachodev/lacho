# Package

One amd64 deb. On a Mac it cross-compiles with Zig. On Linux x86_64 it builds natively.

```bash
./packaging/build --release
# dist/lacho_<version>_amd64.deb
```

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
