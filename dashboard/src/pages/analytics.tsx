import { BarChart3, Loader2, X } from "lucide-react";
import { useEffect, useMemo, useRef, useState, type PointerEvent, type ReactNode } from "react";
import { Link, useParams, useSearchParams } from "react-router-dom";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { v1 } from "@/lib/api";
import { cn, message } from "@/lib/utils";

type Totals = { visitors: number; visits: number; pageviews: number; views_per_visit: number; bounce_rate: number; visit_duration: number };
type Row = { value: string | null; visitors: number; count: number };
type Point = { ts: number; visitors: number; pageviews: number };
type Report = {
  enabled: boolean;
  realtime: number;
  totals: Totals;
  previous: Totals;
  interval: "hour" | "day";
  timeseries: Point[];
  breakdowns: Record<string, Row[]>;
  countries: boolean;
  country_database?: string | null;
  filters: { dimension: string; value: string | null }[];
};

const PERIODS = [
  ["today", "Today"],
  ["24h", "Last 24 hours"],
  ["7d", "Last 7 days"],
  ["30d", "Last 30 days"],
  ["month", "This month"],
  ["12m", "Last 12 months"],
  ["all", "All time"],
] as const;

const DIMENSIONS = ["page", "entry", "exit", "source", "referrer", "utm_medium", "utm_campaign", "country", "device", "browser", "browser_version", "os", "os_version", "event"] as const;
type Dim = (typeof DIMENSIONS)[number];

const DIM_LABEL: Record<Dim, string> = {
  page: "Page",
  entry: "Entry page",
  exit: "Exit page",
  source: "Source",
  referrer: "Referrer",
  utm_medium: "UTM medium",
  utm_campaign: "UTM campaign",
  country: "Country",
  device: "Device",
  browser: "Browser",
  browser_version: "Browser version",
  os: "OS",
  os_version: "OS version",
  event: "Event",
};

const regionNames = (() => {
  try {
    return new Intl.DisplayNames(undefined, { type: "region" });
  } catch {
    return null;
  }
})();

function flag(code: string) {
  if (!/^[A-Z]{2}$/.test(code)) return "";
  return String.fromCodePoint(...[...code].map((c) => 0x1f1a5 + c.charCodeAt(0)));
}

function label(dim: Dim, value: string | null) {
  if (value === null) return dim === "source" || dim === "referrer" ? "Direct / None" : dim === "utm_medium" || dim === "utm_campaign" ? "(none)" : dim.endsWith("_version") ? "Unknown version" : "Unknown";
  if (dim === "country") return `${flag(value)} ${regionNames?.of(value) || value}`.trim();
  return value;
}

function compact(n: number) {
  if (n < 1000) return String(n);
  if (n < 1_000_000) return `${(n / 1000).toFixed(n < 10_000 ? 1 : 0).replace(/\.0$/, "")}k`;
  return `${(n / 1_000_000).toFixed(1).replace(/\.0$/, "")}M`;
}

function duration(s: number) {
  if (!s) return "0s";
  const m = Math.floor(s / 60);
  const sec = Math.round(s % 60);
  if (m >= 60) return `${Math.floor(m / 60)}h ${m % 60}m`;
  return m ? `${m}m ${sec}s` : `${sec}s`;
}

function useReport(appId: string, query: string, tick: number) {
  const [report, setReport] = useState<Report | null>(null);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  useEffect(() => {
    let stop = false;
    setLoading(true);
    v1.get<Report>(`/v1/apps/${appId}/analytics?${query}`)
      .then((r) => { if (!stop) { setReport(r); setError(""); } })
      .catch((e) => { if (!stop) setError(message(e)); })
      .finally(() => { if (!stop) setLoading(false); });
    return () => { stop = true; };
  }, [appId, query, tick]);
  return { report, error, loading };
}

export function Analytics() {
  const { appId = "" } = useParams();
  const [params, setParams] = useSearchParams();
  const [tick, setTick] = useState(0);
  const [toggling, setToggling] = useState(false);
  const [toggleError, setToggleError] = useState("");
  const period = params.get("period") || "7d";
  const filters = DIMENSIONS.filter((d) => params.has(d)).map((d) => [d, params.get(d) ?? ""] as const);

  const query = useMemo(() => {
    const q = new URLSearchParams({ period, tz_offset: String(-new Date().getTimezoneOffset()), limit: "10" });
    for (const [d, v] of filters) q.set(d, v);
    return q.toString();
  }, [params.toString()]);

  const { report, error, loading } = useReport(appId, query, tick);

  // Live visitors and the current numbers refresh every 30 seconds.
  useEffect(() => {
    const t = setInterval(() => { if (document.visibilityState === "visible") setTick((n) => n + 1); }, 30_000);
    return () => clearInterval(t);
  }, []);

  function setParam(key: string, value: string | null) {
    const next = new URLSearchParams(params);
    if (value === null) next.delete(key);
    else next.set(key, value);
    setParams(next, { replace: true });
  }

  async function setEnabled(enabled: boolean) {
    setToggling(true);
    setToggleError("");
    try {
      await v1.send("PATCH", `/v1/apps/${appId}/analytics`, { enabled });
      setTick((n) => n + 1);
    } catch (e) {
      setToggleError(message(e));
    } finally {
      setToggling(false);
    }
  }

  if (!report && loading) {
    return <div className="flex items-center gap-2 py-10 text-sm text-muted-foreground"><Loader2 className="size-4 animate-spin" /> Loading analytics…</div>;
  }
  if (!report) return <p className="text-sm text-destructive">{error}</p>;

  if (!report.enabled && report.totals.visits === 0) {
    return (
      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2"><BarChart3 className="size-4" /> Analytics</CardTitle>
          <CardDescription>See who visits this app: visitors, pages, where they came from, countries and devices.</CardDescription>
        </CardHeader>
        <CardContent className="space-y-4 text-sm">
          <ul className="list-disc space-y-1 pl-5 text-muted-foreground">
            <li>Nothing to install. Lacho adds a small script to this app's HTML pages and counts visits on its own domain.</li>
            <li>No cookies and no IP addresses stored. A visitor is a hash that changes every day, so nobody is followed across days.</li>
            <li>The data stays on this server.</li>
          </ul>
          {toggleError && <p className="text-destructive">{toggleError}</p>}
          <Button type="button" disabled={toggling} onClick={() => setEnabled(true)}>
            {toggling && <Loader2 className="size-4 animate-spin" />} Turn on analytics
          </Button>
        </CardContent>
      </Card>
    );
  }

  const empty = report.totals.visits === 0 && report.previous.visits === 0 && !filters.length;

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-2">
          <select
            className="h-9 rounded-md border bg-background px-3 text-sm shadow-xs"
            value={period}
            onChange={(e) => setParam("period", e.target.value)}
            aria-label="Period"
          >
            {PERIODS.map(([v, l]) => <option key={v} value={v}>{l}</option>)}
          </select>
          <span className="flex items-center gap-2 text-sm text-muted-foreground">
            <span className="relative flex size-2">
              <span className={cn("absolute inline-flex size-full rounded-full", report.realtime > 0 && "animate-ping bg-emerald-400 opacity-75")} />
              <span className={cn("relative inline-flex size-2 rounded-full", report.realtime > 0 ? "bg-emerald-500" : "bg-muted-foreground/40")} />
            </span>
            {report.realtime} current visitor{report.realtime === 1 ? "" : "s"}
          </span>
          {loading && <Loader2 className="size-3.5 animate-spin text-muted-foreground" />}
        </div>
        {!report.enabled && (
          <div className="flex items-center gap-2 text-sm">
            <span className="text-muted-foreground">Analytics is off. These are the visits recorded before.</span>
            <Button type="button" size="sm" disabled={toggling} onClick={() => setEnabled(true)}>Turn on</Button>
          </div>
        )}
      </div>

      {!!filters.length && (
        <div className="flex flex-wrap gap-2">
          {filters.map(([d, v]) => (
            <button key={d} type="button" onClick={() => setParam(d, null)} className="flex items-center gap-1.5 rounded-full border bg-card px-3 py-1 text-xs shadow-xs hover:bg-muted">
              <span className="text-muted-foreground">{DIM_LABEL[d]}</span>
              <span className="font-medium">{label(d, v === "(none)" ? null : v)}</span>
              <X className="size-3 text-muted-foreground" />
            </button>
          ))}
          {filters.length > 1 && (
            <button type="button" className="text-xs text-muted-foreground hover:text-foreground" onClick={() => setParams(new URLSearchParams({ period }), { replace: true })}>
              Clear all
            </button>
          )}
        </div>
      )}
      {error && <p className="text-sm text-destructive">{error}</p>}

      {empty && report.enabled ? (
        <Card>
          <CardContent className="space-y-2 py-10 text-center text-sm">
            <p className="font-medium">Waiting for the first visit</p>
            <p className="text-muted-foreground">Open the app in a browser. Visits show up here within a few seconds.</p>
          </CardContent>
        </Card>
      ) : (
        <Overview report={report} />
      )}

      <div className="grid gap-4 lg:grid-cols-2">
        <Breakdown title="Sources" report={report} tabs={[["source", "Sources"], ["referrer", "Referrers"], ["utm_medium", "Medium"], ["utm_campaign", "Campaign"]]} onPick={setParam} />
        <Breakdown title="Pages" report={report} tabs={[["page", "Top pages"], ["entry", "Entry pages"], ["exit", "Exit pages"]]} onPick={setParam} countLabel={{ page: "Views" }} />
        <Breakdown
          title="Locations"
          report={report}
          tabs={[["country", "Countries"]]}
          onPick={setParam}
          note={
            !report.countries ? (
              <>Countries are off on this server. Turn on <Link to="/settings/analytics" className="underline underline-offset-2 hover:text-foreground">Country lookup</Link> in Host settings.</>
            ) : report.country_database?.startsWith("DBIP") ? (
              <>IP geolocation by <a href="https://db-ip.com" target="_blank" rel="noreferrer" className="underline underline-offset-2 hover:text-foreground">DB-IP</a></>
            ) : undefined
          }
        />
        <Breakdown title="Devices" report={report} tabs={deviceTabs(params.get("browser"), params.get("os"))} onPick={setParam} />
      </div>
      <Breakdown
        title="Custom events"
        report={report}
        tabs={[["event", "Events"]]}
        onPick={setParam}
        countLabel={{ event: "Events" }}
        note={<>Send your own events from the page: <code className="rounded bg-muted px-1 py-0.5 font-mono text-[11px] text-foreground">lacho.track("signup", {"{ plan: \"pro\" }"})</code></>}
      />

      {report.enabled && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border bg-card px-4 py-3 text-sm">
          <p className="text-muted-foreground">No cookies. Visitors are counted with a hash that changes daily. Data stays on this server.</p>
          <Button type="button" size="sm" variant="outline" disabled={toggling} onClick={() => setEnabled(false)}>Turn off</Button>
        </div>
      )}
      {toggleError && <p className="text-sm text-destructive">{toggleError}</p>}
    </div>
  );
}

type Metric = { key: keyof Totals; label: string; format: (n: number) => string; lowerIsBetter?: boolean };
const METRICS: Metric[] = [
  { key: "visitors", label: "Visitors", format: compact },
  { key: "visits", label: "Visits", format: compact },
  { key: "pageviews", label: "Pageviews", format: compact },
  { key: "views_per_visit", label: "Views / visit", format: (n) => n.toFixed(2).replace(/\.?0+$/, "") || "0" },
  { key: "bounce_rate", label: "Bounce", format: (n) => `${Math.round(n)}%`, lowerIsBetter: true },
  { key: "visit_duration", label: "Duration", format: duration },
];

function Change({ now, before, lowerIsBetter }: { now: number; before: number; lowerIsBetter?: boolean }) {
  if (!before) return <span className="text-xs text-muted-foreground">{now ? "new" : "—"}</span>;
  const pct = Math.round(((now - before) / before) * 100);
  if (pct === 0) return <span className="text-xs text-muted-foreground">0%</span>;
  const good = lowerIsBetter ? pct < 0 : pct > 0;
  return <span className={cn("text-xs font-medium", good ? "text-emerald-600 dark:text-emerald-400" : "text-red-600 dark:text-red-400")}>{pct > 0 ? "↑" : "↓"} {Math.abs(pct)}%</span>;
}

function Overview({ report }: { report: Report }) {
  const [metric, setMetric] = useState<"visitors" | "pageviews">("visitors");
  return (
    <Card className="gap-0 py-0">
      <div className="grid grid-cols-2 border-b sm:grid-cols-3 lg:grid-cols-6">
        {METRICS.map((m) => {
          const chartable = m.key === "visitors" || m.key === "pageviews";
          const active = chartable && metric === m.key;
          return (
            <button
              key={m.key}
              type="button"
              disabled={!chartable}
              onClick={() => chartable && setMetric(m.key as "visitors" | "pageviews")}
              className={cn("relative px-4 py-3 text-left disabled:cursor-default", chartable && "hover:bg-muted/40")}
            >
              <p className={cn("text-[11px] font-medium uppercase tracking-wider", active ? "text-primary" : "text-muted-foreground")}>{m.label}</p>
              <p className="mt-1 text-2xl font-semibold tabular-nums">{m.format(report.totals[m.key])}</p>
              <Change now={report.totals[m.key]} before={report.previous[m.key]} lowerIsBetter={m.lowerIsBetter} />
              {active && <span className="absolute inset-x-4 bottom-0 h-0.5 rounded-full bg-primary" />}
            </button>
          );
        })}
      </div>
      <div className="px-2 pb-2 pt-4 sm:px-4">
        <Chart points={report.timeseries} interval={report.interval} metric={metric} />
      </div>
    </Card>
  );
}

function Chart({ points, interval, metric }: { points: Point[]; interval: "hour" | "day"; metric: "visitors" | "pageviews" }) {
  const ref = useRef<SVGSVGElement>(null);
  const box = useRef<HTMLDivElement>(null);
  const [hover, setHover] = useState<number | null>(null);
  const [W, setW] = useState(800);
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    const ro = new ResizeObserver(([e]) => setW(Math.max(280, Math.round(e.contentRect.width))));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  const H = 224, PAD_L = 36, PAD_B = 22, PAD_T = 10;
  const values = points.map((p) => p[metric]);
  const max = Math.max(1, ...values);
  const nice = (() => {
    const exp = Math.pow(10, Math.floor(Math.log10(max)));
    const step = [1, 2, 2.5, 5, 10].map((m) => m * exp).find((s) => max / s <= 4) || exp * 10;
    return Math.ceil(max / step) * step;
  })();
  const x = (i: number) => PAD_L + (points.length <= 1 ? 0 : (i / (points.length - 1)) * (W - PAD_L - 4));
  const y = (v: number) => PAD_T + (1 - v / nice) * (H - PAD_T - PAD_B);
  const line = points.map((p, i) => `${i ? "L" : "M"}${x(i).toFixed(1)},${y(p[metric]).toFixed(1)}`).join("");
  const area = points.length ? `${line}L${x(points.length - 1).toFixed(1)},${y(0)}L${x(0).toFixed(1)},${y(0)}Z` : "";
  const fmt = (ts: number, long = false) => {
    const d = new Date(ts * 1000);
    if (interval === "hour") return long ? d.toLocaleString(undefined, { weekday: "short", hour: "numeric", minute: "2-digit" }) : d.toLocaleTimeString(undefined, { hour: "numeric" });
    return d.toLocaleDateString(undefined, long ? { weekday: "short", month: "short", day: "numeric", year: "numeric" } : { month: "short", day: "numeric" });
  };
  const ticks = [0, 0.25, 0.5, 0.75, 1].map((f) => Math.round(nice * f));
  const every = Math.max(1, Math.ceil(points.length / Math.max(2, Math.floor(W / 110))));

  function move(e: PointerEvent) {
    const svg = ref.current;
    if (!svg || !points.length) return;
    const r = svg.getBoundingClientRect();
    const px = ((e.clientX - r.left) / r.width) * W;
    const i = Math.round(((px - PAD_L) / (W - PAD_L - 4)) * (points.length - 1));
    setHover(Math.max(0, Math.min(points.length - 1, i)));
  }

  const hp = hover !== null ? points[hover] : null;
  return (
    <div ref={box} className="relative">
      <svg ref={ref} width={W} height={H} viewBox={`0 0 ${W} ${H}`} className="block max-w-full touch-none select-none" onPointerMove={move} onPointerLeave={() => setHover(null)} role="img" aria-label={`${metric} over time`}>
        <defs>
          <linearGradient id="lacho-area" x1="0" x2="0" y1="0" y2="1">
            <stop offset="0%" style={{ stopColor: "var(--color-primary)", stopOpacity: 0.28 }} />
            <stop offset="100%" style={{ stopColor: "var(--color-primary)", stopOpacity: 0 }} />
          </linearGradient>
        </defs>
        {ticks.map((t) => (
          <g key={t}>
            <line x1={PAD_L} x2={W} y1={y(t)} y2={y(t)} className="stroke-border" strokeDasharray={t ? "3 4" : undefined} />
            <text x={PAD_L - 8} y={y(t) + 3.5} textAnchor="end" className="fill-muted-foreground text-[11px] tabular-nums">{compact(t)}</text>
          </g>
        ))}
        {points.map((p, i) => (i % every === 0 ? (
          <text key={p.ts} x={x(i)} y={H - 5} textAnchor={i === 0 ? "start" : "middle"} className="fill-muted-foreground text-[11px]">{fmt(p.ts)}</text>
        ) : null))}
        <path d={area} fill="url(#lacho-area)" />
        <path d={line} fill="none" className="stroke-primary" strokeWidth="2" strokeLinejoin="round" strokeLinecap="round" />
        {hp && hover !== null && (
          <>
            <line x1={x(hover)} x2={x(hover)} y1={PAD_T} y2={y(0)} className="stroke-muted-foreground/40" />
            <circle cx={x(hover)} cy={y(hp[metric])} r="4" className="fill-background stroke-primary" strokeWidth="2" />
          </>
        )}
      </svg>
      {hp && hover !== null && (
        <div
          className="pointer-events-none absolute top-0 z-10 -translate-x-1/2 rounded-md border bg-popover px-3 py-2 text-xs text-popover-foreground shadow-md"
          style={{ left: Math.min(Math.max(x(hover), 70), W - 70) }}
        >
          <p className="font-medium">{fmt(hp.ts, true)}</p>
          <p className="mt-1 tabular-nums"><span className="text-muted-foreground">Visitors</span> {hp.visitors.toLocaleString()}</p>
          <p className="tabular-nums"><span className="text-muted-foreground">Pageviews</span> {hp.pageviews.toLocaleString()}</p>
        </div>
      )}
    </div>
  );
}

/** Picking a browser, or iOS or Android, shows its versions in that tab. */
function deviceTabs(browser: string | null, os: string | null): [Dim, string][] {
  return [
    ["device", "Devices"],
    browser ? ["browser_version", `${browser} versions`] : ["browser", "Browsers"],
    os === "iOS" || os === "Android" ? ["os_version", `${os} versions`] : ["os", "Operating systems"],
  ];
}

function Breakdown({
  title, report, tabs, onPick, countLabel = {}, note,
}: {
  title: string;
  report: Report;
  tabs: [Dim, string][];
  onPick: (dim: string, value: string) => void;
  countLabel?: Partial<Record<Dim, string>>;
  note?: ReactNode;
}) {
  // By position, so a tab can switch to a drill-down (Chrome -> its versions).
  const [index, setIndex] = useState(0);
  const tab = tabs[Math.min(index, tabs.length - 1)][0];
  const rows = report.breakdowns[tab] || [];
  const top = Math.max(1, ...rows.map((r) => r.visitors));
  const filtered = report.filters.some((f) => f.dimension === tab);
  return (
    <Card className="gap-3">
      <CardHeader className="flex flex-row flex-wrap items-center justify-between gap-2 space-y-0">
        <CardTitle className="text-sm">{tabs.length === 1 ? tabs[0][1] : title}</CardTitle>
        {tabs.length > 1 && (
          <div className="flex flex-wrap gap-1">
            {tabs.map(([d, l], i) => (
              <button key={d} type="button" onClick={() => setIndex(i)} className={cn("rounded-md px-2 py-1 text-xs", tab === d ? "bg-muted font-medium text-foreground" : "text-muted-foreground hover:text-foreground")}>
                {l}
              </button>
            ))}
          </div>
        )}
      </CardHeader>
      <CardContent className="space-y-1">
        <div className="flex justify-between px-2 pb-1 text-[11px] font-medium uppercase tracking-wider text-muted-foreground">
          <span>{DIM_LABEL[tab]}</span>
          <span className="flex gap-6"><span className="w-14 text-right">Visitors</span>{countLabel[tab] && <span className="w-14 text-right">{countLabel[tab]}</span>}</span>
        </div>
        {!rows.length && <p className="px-2 py-6 text-center text-sm text-muted-foreground">No data yet</p>}
        {rows.map((r) => (
          <button
            key={r.value ?? "\u0000none"}
            type="button"
            disabled={filtered}
            title={filtered ? undefined : `Filter by ${label(tab, r.value)}`}
            onClick={() => onPick(tab, r.value ?? "(none)")}
            className="group relative flex w-full items-center justify-between gap-3 overflow-hidden rounded-md px-2 py-1.5 text-left text-sm disabled:cursor-default"
          >
            <span className="absolute inset-y-0 left-0 rounded-md bg-primary/10 transition-[width] group-enabled:group-hover:bg-primary/15" style={{ width: `${(r.visitors / top) * 100}%` }} />
            <span className="relative min-w-0 truncate">{label(tab, r.value)}</span>
            <span className="relative flex shrink-0 gap-6 tabular-nums">
              <span className="w-14 text-right font-medium">{compact(r.visitors)}</span>
              {countLabel[tab] && <span className="w-14 text-right text-muted-foreground">{compact(r.count)}</span>}
            </span>
          </button>
        ))}
        {note && <p className="px-2 pt-2 text-xs text-muted-foreground">{note}</p>}
      </CardContent>
    </Card>
  );
}
