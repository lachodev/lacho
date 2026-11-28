# Personal production: Let’s Encrypt TLS

Use this once you have a VPS (or home box) with a public IP and a domain you control.
Full single-box runbook: [`GO_LIVE.md`](GO_LIVE.md). The `control`, `edge` and `orch` names below are from the earlier three-part setup; today they are one `lacho.toml` ([`PACKAGING.md`](PACKAGING.md)).

## Prerequisites

1. **DNS** — paste records at whoever already hosts `{public_base}`. Lacho does not talk to a DNS vendor.
   - App default host: `{app_id}.{public_base}` is covered by the platform wildcard leaf — no per-app cert.
   - Custom exact names: CNAME → `{app_id}.{public_base}` (HTTP-01).
   - Apex: ALIAS/flattening to `{app_id}.{public_base}` (HTTP-01; not an A record to our IP).
   - Customer wildcards (`*.shop.example.com`): traffic CNAME plus `_acme-challenge.{pattern}` CNAME to the ACME target shown in the dashboard (DNS-01).
   - Platform wildcard: NS-delegate `acme.{public_base}` to this box, plus `_acme-challenge.{public_base}` CNAME (see [`GO_LIVE.md`](GO_LIVE.md#dns)).
2. **Ports** — `lacho-edge` must own public **:80** and **:443** (HTTP-01 + HTTPS). Control must own public **UDP/53** when `[tls.acme.dns].listen` is set.
3. Matching **orch token** in control `[orch].shared_token` and edge `[orch].token` (edge dials control).

## Config

**Control** (`control.toml`) — start on staging:

```toml
public_base = "lacho.dev"
public_url_scheme = "https"

[orch]
shared_token = "${LACHO_ORCH_TOKEN}"

[tls]
mode = "acme"

[tls.acme]
directory = "letsencrypt-staging"   # switch to "letsencrypt" after it works
email = "you@example.com"
agree_tos = true
account_credentials = "data/acme-account.json"

[tls.acme.dns]
listen = "0.0.0.0:53"
```

**Edge**: `http_listen = "0.0.0.0:80"`, `https_listen = "0.0.0.0:443"`,
`http_https_redirect = true`. ACME `/.well-known/acme-challenge/` is served
in-process; Pingora SNI selects the platform wildcard or a per-host custom
leaf (guest certs are never merged into `server.crt`).

## Flow

1. Start host → edge → control (production `edge.toml`).
2. Control issues the platform leaf:
   - `{public_base}` via HTTP-01
   - `*.{public_base}` via DNS-01 (covers `www` and `{app_id}.{public_base}`)
3. Create app, deploy, confirm `https://{app_id}.{public_base}/` (platform wildcard).
4. Add custom domain in dashboard → set the listed DNS records → **Check DNS**.
5. On verify, control:
   - Confirms CNAME/ALIAS to `{app_id}.{public_base}`
   - For wildcards, also confirms the `_acme-challenge` CNAME
   - Issues **one leaf per hostname** (HTTP-01 for exact names, DNS-01 for `*.pattern`)
   - Enqueues the PEM to edge; Pingora SNI picks it up without rewriting `server.crt`
6. Renew: control re-issues when any cert is within **30 days** of expiry.

## Staging → production CA

When staging HTTPS works in the browser (expect a staging warning):

1. Stop control.
2. Remove `data/acme-account.json` (staging account).
3. Set `directory = "letsencrypt"`.
4. Start control and re-verify domains (or wait for renew).

## Failure checklist

| Symptom | Check |
|---|---|
| Verify fails with TLS issuance (exact name) | Port 80 public? Edge ACME route? `curl http://YOUR_HOST/.well-known/acme-challenge/test` after publishing |
| Wildcard / platform `*.` cert fails | `[tls.acme.dns].listen` bound? UDP/53 public? `acme.{public_base}` NS-delegated? `_acme-challenge` CNAME in the dashboard? |
| DNS verify fails | CNAME/ALIAS exact target `{app_id}.{public_base}` |
| HTTPS wrong cert / self-signed | Edge has the hostname PEM? `ls state_dir/certs/{hostname}/` — guest certs are never merged into `server.crt` |
| Rate limited | Stay on staging while debugging; LE production has weekly limits |
