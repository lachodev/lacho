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
| `/opt/lacho/addons/` | SQLite, Postgres, Valkey, and the Postgres prefix |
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

The box needs Node and a Rust toolchain on the service `PATH`. The dashboard and every app are built there on deploy.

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
