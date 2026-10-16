# Engine agent notes

See [`.cursor/rules/ownership-boundaries.mdc`](.cursor/rules/ownership-boundaries.mdc)
and [`.cursor/rules/nodejs-runtime-not-lacho-apps.mdc`](.cursor/rules/nodejs-runtime-not-lacho-apps.mdc).

Short version:

- **Perf / density** → `bench/` (`density-real.mjs` + Rust load gen)
- **Correctness / CI** → `test/`
- **Deb packages** → each plane `./build --release` (user/group `lacho`)

Do not put benchmark orchestrators under `test` because the harness lives there.

## Planes & first-party apps

- **Control is private**; **lacho-api** is the public scoped-key/webhook surface.
- Control schema changes are explicit (`migrate`). The platform Bearer is
  `LACHO_PLATFORM_KEY` in env (not an org token, not in sqlite).
- Provision an org, then create first-party apps (`api`, `dashboard`) with the
  platform key; TOML `control_access` independently maps to host
  `egress.allow_control`.
- Develop api/dashboard **outside** Lacho while they change fast; dogfood inside
  when stable. Details: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) §10,
  operator runbook: [`docs/GO_LIVE.md`](docs/GO_LIVE.md).

## Node contract

The platform is a Node.js runtime. Guests stay ordinary Node apps. If a valid
Node program fails to compile or run, fix `runtime/js`, edge, or host (and add
a test). **NEVER** change `apps/api`, `apps/dashboard`, or a tenant app when
the issue is the runtime — no cookie skips, path-vs-key hacks, or guest
`Buffer` unpack. Never tell the app to wrap `main()`, drop top-level `await`,
or add Lacho-only files.
