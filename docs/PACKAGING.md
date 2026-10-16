# Lacho — Packages

Each plane builds its own Linux amd64 deb. No container and no root orchestrator.

## Mac setup

```bash
brew install zig dpkg rustup
export PATH="$(brew --prefix rustup)/bin:$PATH"
rustup default stable
cargo install cargo-zigbuild
rustup target add x86_64-unknown-linux-gnu
```

## Build

```bash
(cd host && ./build --release)      # → host/dist/*.deb
(cd control && ./build --release)   # → control/dist/*.deb
(cd edge && ./build --release)      # → edge/dist/*.deb
```

- Mac: `--release` uses Zig to cross-compile Linux x86_64 ELF.
  `./build` raises `ulimit -n` to the hard max first (Zig opens every `.rlib` at link).
- Linux x86_64: `--release` uses native `cargo build --release`; Zig is not needed.
- `./build` without a flag is a normal local debug build.
- `./build --clean` runs `cargo clean` and removes that project’s `dist/`.

Host ships `runtimes/javy.wasm` and addon modules under `/opt/lacho/addons/`
(`lacho-sqlite.wasm`, `lacho-postgres.wasm`, `lacho-valkey.wasm`). The release
build runs `runtime/js` `build:runtime` and `addons/build.sh` when those files are missing
**or older than** their sources. A host binary rebuild alone does not refresh a stale wasm.

JS shims (`runtime/js/shims/*.js`, including `fetch.js` and `http.cjs`) are
**not** inside `javy.wasm`. Control copies them into `/opt/lacho/control/js`
and esbuild injects them into each app at deploy. A host restart cannot pick
up a shim change. Rebuild and install `lacho-control`, then redeploy the app.
Guest boot must log the new `shims=gopn-*` stamp.

Control ships the Linux app compiler: Javy, fnm, `build.mjs`, shims, libraries,
Linux x64 npm dependencies for that compiler, and a prebuilt
`tools/lacho-qjs-compile` (pack-time QuickJS bytecode for Next lazy VFS). Its
first release build downloads and checksum-verifies the pinned Javy and fnm
archives under `.toolchain/linux-amd64/`; later builds reuse them. The package
does not ship Node or a Rust toolchain — deploys must not compile
`lacho-qjs-compile` on the box. Default Node is Ubuntu `nodejs` + `npm`
(`Depends`; Debian splits them). `package.json` `engines.node`
(including npm `||` / `>=` / `<` ranges) selects a major; fnm installs it
when OS Node does not already fit. `.nvmrc` is ignored. Bump the fnm pin in
`control/build` to update fnm. `build-essential` and `python3` are also
`Depends` so `npm` native addons (`node-gyp`) can compile at install time.
Package tarballs are cached under `[build].pkg_cache` (`/opt/lacho/control/cache/build/pkg`);
the git checkout lives under `{pkg_cache}/../work` (not `/tmp`, so Docker can
bind-mount it with systemd `PrivateTmp=yes`) and is deleted after each deploy.
`postinst` adds `lacho` to the `docker` group when that group exists (systemd
then loads it from the user record on restart). pnpm, yarn, and
bun are **not** Depends — install them on the host if apps use those lockfiles
(see [`GO_LIVE.md`](GO_LIVE.md) §2).

Edge ships `lacho-edge` and a pinned Static Web Server binary under
`/opt/lacho/bin`, their configs, and systemd units `lacho-edge` and
`lacho-static-web-server`. Its first release build downloads and
checksum-verifies the static-server archive under `.toolchain/linux-amd64/`;
later builds reuse it. Bump the pin and checksum in `edge/build` to update
that binary. No separate proxy or static-server package is required on the
box.

For filesystem assets, control generates Brotli (`.br`) and gzip (`.gz`)
sidecars during deploy. Static Web Server serves the best accepted sidecar and
falls back to on-the-fly compression when one is absent.

Copy the three debs to the Ubuntu server, then install them there:

```bash
sudo apt install ./lacho-host_*.deb ./lacho-control_*.deb ./lacho-edge_*.deb
```

Services run as **`lacho` / `lacho`**. Tree: `/opt/lacho` except systemd units and host sysctl (`/etc/sysctl.d/`).

The units load optional operator-owned
`/opt/lacho/config/{host,control,edge}.env` files. Packages do not ship secrets.
TOML remains the configuration schema and resolves `${NAME}` from each
service's process environment. Units do not automatically restart after
process failure.

## Package version

The filename includes the current Git commit. A suffix such as `-dirty` means
the working tree had uncommitted changes when the package was built. The deb is
usable, but it cannot be reproduced from that commit alone. Commit or stash
changes before producing a release package.
