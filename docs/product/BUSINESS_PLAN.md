> Product thesis (not an operator or engineering runbook). See [`README.md`](README.md).

# Lacho — Business Plan

> **Lacho idle cost. Lacho cold start. Lacho config.**
> Push a backend, get a live URL with a database in seconds. Free while it sleeps. Pay only when it scales.

---

## 1. The thesis in one sentence

The marginal cost of hosting a **dormant** application can be driven to ~$0, and whoever does that can offer a free tier no incumbent can match — capturing the explosive long tail of AI-generated ("vibecoder") apps that are mostly idle, then monetizing the small fraction that grow.

## 2. The wedge: cost-to-serve as a weapon (not a discount)

We are **not** competing on price. We are competing on **cost-to-serve an idle app**, driven as close to $0 as physics allows. That single metric unlocks the entire strategy:

- **A free tier that doesn't bleed.** If a dormant app costs us ~$0.01–0.15/month, we can host *millions* of free apps for the cost of converting a few percent. Competitors whose idle app sits in an always-on container or a paid instance cannot match this without lighting money on fire.
- **The unservable long tail becomes our moat.** ~95% of vibecoder apps do nothing ~95% of the time. To AWS/Render/Vercel that tail is a *cost*; to us it's *free inventory* we can host profitably.
- **High margin on the winners.** The few apps that get real traffic convert to paid, where margin funds R&D, support, and growth.

This is the **Cloudflare / Firebase playbook** (near-lacho marginal cost per idle unit → generous free tier → developer land-grab → monetize the growers), applied specifically to the vibecoder wave.

## 3. Target customer

**Vibecoders**: people shipping apps generated largely by AI, often with little ops knowledge. They produce many small apps, most with near-lacho traffic. They value *frictionless deploy* and *not getting charged for a toy* far more than knobs, regions, or compliance.

## 4. What customers actually buy (the product is DX, density is the enabler)

The thing that wins customers is the experience:

> **`push` → live URL + working database in ~2 seconds, $0.**

Density/efficiency is what lets us *offer* that experience without dying. Keep them mentally separate:
- **Density = survival** (how large a free tier we can sustain).
- **Developer experience = growth** (why people switch to us).

## 5. Pricing model

| Tier | Price | What you get |
|---|---|---|
| **Play** | $0 | 1 organization, 5 apps, SQLite only, 512 MB peak RAM, ~365 GB-hours/month, 300 build minutes |
| **Vibe** | paid | 3 organizations, 25 apps, Postgres, ~1095 GB-hours, 1000 build minutes |
| **Studio** | paid | 10 organizations, 100 apps, ~3650 GB-hours, 3000 build minutes |

Idle apps should not hold RAM. GB-hours is time spent warm at up to 512 MB, not a 400 MB monthly ceiling. Organization count is on the account (dashboard user), not copied onto each org.

**Core loop:** free while asleep → app gets real traffic → smooth upgrade prompt → paid. The free→paid trigger is "you're now active enough that it costs us money," which is exactly when the customer is also getting real value.

### 5a. The customer buys one app package, not N internal processes

An app may contain a guest plus SQLite, pglite, search, graph, or future addon
WASMs. Those are isolated modules internally, but product and billing treat
them as **one package**:

- CPU usage is guest fuel + addon fuel summed by `app_id`.
- Memory is one aggregate package allowance shared by all attached modules.
- Requests, egress, snapshots, and durable addon files roll up to the app.
- Adding three addons does not grant three resource allowances and does not
  automatically charge for three services.

The addon catalog improves product breadth without recreating Supabase-style
network-service economics. Plans sell a resource envelope and convenience;
addon-specific storage or licensed capabilities can have explicit pricing
later. Compute accounting remains package-level.

For dynamic/shared plans, active apps consume rolling/monthly CPU credits and
compete according to plan priority. Memory is intended as a fixed account-wide
pool across that account's apps (not designed in the control plane yet).
Reserved plans can later buy a minimum CPU share and memory reservation. Both
map directly to finite VPS/node CPU, RAM, disk, and egress.

## 6. Why this is bootstrappable (no VC)

This is one of the few infra businesses a solo founder can self-fund, *because* idle cost is ~$0:
- Dormant apps don't consume RAM/CPU, so a single cheap bare-metal box can carry a very large free base.
- The business self-funds: paid "growers" cover the infra; idle apps are nearly free to carry.
- No need for a large team to launch — the WASM sandbox does much of the heavy lifting that normally requires a platform/security team (see Architecture).

## 7. Competitive landscape (be honest)

- **Render / Railway / Fly** — mid-market, largely always-on instances. We beat them ~5x on the idle long tail; not our real threat.
- **Cloudflare Workers + D1 / Durable Objects** — the *real* competitor. Already runs at near-lacho idle cost (V8 isolates), generous free tier, SQLite-per-app. Our edge over them must be (a) **DX for full "app + colocated DB" deploys** and (b) flat, predictable pricing — *not* raw cost, which they've already commoditized.
- **Vercel / Netlify** — frontend-led; backend + DB story is fragmented and metered.
- **Supabase** — bundles Postgres + Auth + Realtime + Storage + Edge Functions + Vector behind a nice SDK. Pro starts at $25/mo. Their architecture requires *separate services and network hops for each feature*. Lacho colocates isolated addon WASMs in one metered app slot at $0 idle. (See §7b.)

**Implication:** the moat is not "physics." Wasmtime-class density is commoditized (Fastly Compute@Edge and Fermyon Spin already ship it). Our defensibility is **DX + the colocated SQLite addon bundled into one app slot and one bill**, where Cloudflare bills the DB separately.

### 7b. Supabase displacement — absorb the stack

Supabase sells 7+ services glued together. Lacho can absorb them because every
feature runs in the same process:

| Supabase feature | Their implementation | Lacho replacement | Our cost |
|---|---|---|---|
| **Database** | Managed Postgres ($25/mo+) | Colocated SQLite addon WASM, $0 idle | Already built |
| **Auth** | GoTrue (separate service) | Bring your own npm stack (`jsonwebtoken`, `express-session`, `bcryptjs` via shim); platform OAuth for dashboard login later | No Lacho auth SDK |
| **Realtime** | Elixir Phoenix on PG WAL | Single-writer knows every mutation; push to WS | Medium effort |
| **Storage** | S3-compatible blob store | Blobs in SQLite (small) or platform store (large) | Easy |
| **Edge Functions** | Deno serverless | **This IS Lacho**, but 100x denser | Already built |
| **PostgREST / auto-API** | Generated REST from schema | Generated from `sqlite_master` | ~200 lines JS |
| **Full-text search** | Postgres FTS | SQLite FTS5 (already compiled in) | Free |
| **Vector / AI** | pgvector extension | sqlite-vec in the SQLite addon or a dedicated addon WASM | Build-time |

**Structural advantage:** Supabase's per-feature architecture requires network hops
(app → Edge Function → Postgres → GoTrue → S3). Lacho runs guest and addons in one
host process with a compact cross-WASM ABI and no network latency. Their idle cost floor is the Postgres
instance ($25/mo). Ours is lacho.

**Pitch:** *"Supabase + Vercel + Render in one push, at $0."*

## 8. The honest risks (what actually kills this)

1. **The compiler gap.** Phase 0 verdict: **GO** — Javy + shims + warm host path works
   for Express-style apps (~28 KB dynamic modules). Remaining risk is **coverage**
   (full npm express, Next/Nuxt SSR), not "can JS run at all." Expand shims incrementally;
   north star remains maximum Node compatibility.
2. **QuickJS performance.** QuickJS is ~10-100x slower than V8 for raw compute. But vibecoder apps are I/O-bound: the expensive work (SQL queries, vector search) runs in compiled SQLite addon WASM, not in the JS interpreter. For request-handler logic (parse JSON, build response), QuickJS is fast enough.
3. **Durability vs. latency physics.** "In-RAM DB, no network" and "survives a crash" cannot both be true on the same write. Durable writes require fsync or a network log hop. Our real guarantee is **"durable within N ms; may lose the last few writes on host loss."** Say this out loud; design for it.
4. **Free-tier abuse & runaway cost (existential for a bootstrapper).** A free platform running anonymous arbitrary code attracts miners, spam, phishing, DDoS origins. Uncapped, one viral app or one abuser produces a bill we can't pay or gets our provider account/IPs banned. **Resource ceilings + egress control + kill switch are day-1, not "later."**
5. **Active-cost convergence.** WASM doesn't make computation cheaper, only idle/cold-start cheaper. If too many free apps wake at once, margin evaporates. The metering valve is what keeps the model solvent.
6. **Scheduler fairness.** Per-request fuel prevents one request from running
   forever, but it does not stop many apps from oversubscribing host threads or
   one tenant from consuming its allowance continuously. Public production
   requires a core-sized execution gate, rolling CPU credits, weighted plan
   priority, and wall-clock interruption.

## 9. What we explicitly defer

- SOC2 / ISO / HIPAA / enterprise compliance — until a paying enterprise demands it.
- GDPR legal apparatus (DPAs, residency) — baseline hygiene only at first.
- Multi-region, HA, formal SLAs, billing portal polish — duct tape until people pay.

**Not deferrable:** the cost valve (aggregate app-package
CPU/memory/request/egress/storage ceilings), multicore admission/fairness, and
abuse control. These are survival, not security theater.

## 10. 30-day validation goal

Prove the unit economics empirically, not rhetorically. By day 30 we want a defensible number:

> "On a single $X bare-metal box we sustain **N concurrent active** instances and **M total** dormant apps, at RSS ≤ R GB, with p99 wake latency ≤ L ms — i.e. cost-to-serve an idle app = $C."

That number *is* the maximum sustainable free-tier size, which *is* the customer ceiling. (See `ROADMAP.md`.)
