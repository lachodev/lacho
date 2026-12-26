import { BarChart3, ChevronDown, ChevronRight, Filter, Laptop, Loader2, Monitor, Smartphone, Tablet, X } from "lucide-react";
import { useEffect, useMemo, useRef, useState, type PointerEvent, type ReactNode } from "react";
import { Link, NavLink, useParams, useSearchParams } from "react-router-dom";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { v1 } from "@/lib/api";
import { cn, message } from "@/lib/utils";

// ----------------------------------------------------------------------
// Data

type Totals = { visitors: number; visits: number; pageviews: number; views_per_visit: number; bounce_rate: number; visit_duration: number; events: number };
type Row = { value: string | null; visitors: number; count: number };
type Point = { ts: number; visitors: number; pageviews: number; visits: number; bounce_rate: number; visit_duration: number; views_per_visit: number };
type Report = {
  enabled: boolean;
  realtime: number;
  totals: Totals;
  previous: Totals;
  interval: "hour" | "day";
  timeseries: Point[];
  previous_timeseries: Point[];
  live: { visitors: number; minutes: number[] };
  breakdowns: Record<string, Row[]>;
  countries: boolean;
  country_database?: string | null;
  filters: { dimension: string; value: string | null }[];
};
type Step = { ts: number; name: string; path: string; props: Record<string, unknown> | null };
type Session = {
  id: number; visitor: string; start: number; end: number; pageviews: number; events: number;
  entry: string | null; exit: string | null; source: string | null; referrer: string | null;
  utm_medium: string | null; utm_campaign: string | null; country: string | null; device: string | null;
  browser: string | null; browser_version: string | null; os: string | null; os_version: string | null;
  steps: Step[];
};
type Sessions = { counts: { all: number; bounced: number; engaged: number; events: number }; items: Session[]; cursor: string | null };
type RecentEvent = { ts: number; name: string; path: string; props: Record<string, unknown> | null; session: number; visitor: string; country: string | null; device: string | null; browser: string | null; os: string | null };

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

const VIEWS = [
  ["", "Overview"],
  ["sessions", "Sessions"],
  ["pages", "Pages"],
  ["countries", "Countries"],
  ["events", "Events"],
] as const;
type View = (typeof VIEWS)[number][0];

/** Breakdowns and rows each view needs from the report. */
const VIEW_REPORT: Record<View, { dims?: string; limit: number }> = {
  "": { limit: 10 },
  sessions: { dims: "none", limit: 10 },
  pages: { dims: "page,entry,exit", limit: 200 },
  countries: { dims: "country", limit: 300 },
  events: { dims: "event", limit: 100 },
};

// ----------------------------------------------------------------------
// Formatting

const regionNames = (() => {
  try {
    return new Intl.DisplayNames(undefined, { type: "region" });
  } catch {
    return null;
  }
})();

function flag(code: string | null) {
  if (!code || !/^[A-Z]{2}$/.test(code)) return "";
  return String.fromCodePoint(...[...code].map((c) => 0x1f1a5 + c.charCodeAt(0)));
}

function countryName(code: string | null) {
  if (!code) return "Unknown";
  return regionNames?.of(code) || code;
}

function label(dim: Dim, value: string | null) {
  if (value === null) return dim === "source" || dim === "referrer" ? "Direct / None" : dim === "utm_medium" || dim === "utm_campaign" ? "(none)" : dim.endsWith("_version") ? "Unknown version" : "Unknown";
  if (dim === "country") return `${flag(value)} ${countryName(value)}`.trim();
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

function clock(ts: number) {
  return new Date(ts * 1000).toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
}

function day(ts: number) {
  const d = new Date(ts * 1000);
  const today = new Date();
  const yesterday = new Date(Date.now() - 86_400_000);
  if (d.toDateString() === today.toDateString()) return "Today";
  if (d.toDateString() === yesterday.toDateString()) return "Yesterday";
  return d.toLocaleDateString(undefined, { weekday: "short", month: "short", day: "numeric" });
}

const ADJECTIVES = ["Amber", "Azure", "Brave", "Calm", "Coral", "Crimson", "Dusty", "Eager", "Fuzzy", "Gentle", "Golden", "Gray", "Happy", "Ivory", "Jade", "Lucky", "Mellow", "Misty", "Noble", "Olive", "Quiet", "Rapid", "Rosy", "Rusty", "Silver", "Sleepy", "Sunny", "Swift", "Teal", "Velvet", "Witty", "Zesty"];
const ANIMALS = ["Badger", "Beaver", "Bison", "Crane", "Dolphin", "Falcon", "Ferret", "Fox", "Gecko", "Heron", "Ibis", "Koala", "Lemur", "Lynx", "Marten", "Moose", "Narwhal", "Otter", "Owl", "Panda", "Puffin", "Quokka", "Raven", "Seal", "Sparrow", "Tapir", "Tiger", "Toucan", "Walrus", "Wombat", "Yak", "Zebra"];

/** A friendly name for the day's anonymous visitor hash. */
function visitorName(visitor: string) {
  let h = 2166136261;
  for (let i = 0; i < visitor.length; i++) h = Math.imul(h ^ visitor.charCodeAt(i), 16777619);
  h >>>= 0;
  return `${ADJECTIVES[h % ADJECTIVES.length]} ${ANIMALS[Math.floor(h / ADJECTIVES.length) % ANIMALS.length]}`;
}

function DeviceIcon({ device, className }: { device: string | null; className?: string }) {
  const Icon = device === "Mobile" ? Smartphone : device === "Tablet" ? Tablet : device === "Laptop" ? Laptop : Monitor;
  return <Icon className={cn("size-3.5", className)} aria-label={device ?? "Unknown device"} />;
}

// ----------------------------------------------------------------------
// Fetching

function useJson<T>(url: string | null, tick: number) {
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  useEffect(() => {
    if (!url) return;
    let stop = false;
    setLoading(true);
    v1.get<T>(url)
      .then((r) => { if (!stop) { setData(r); setError(""); } })
      .catch((e) => { if (!stop) setError(message(e)); })
      .finally(() => { if (!stop) setLoading(false); });
    return () => { stop = true; };
  }, [url, tick]);
  return { data, error, loading };
}

// ----------------------------------------------------------------------
// Shell: sub-pages, period, live, filters

export function Analytics() {
  const { appId = "", "*": rest = "" } = useParams();
  const view = (VIEWS.find(([v]) => v === rest)?.[0] ?? "") as View;
  const [params, setParams] = useSearchParams();
  const [tick, setTick] = useState(0);
  const [toggling, setToggling] = useState(false);
  const [toggleError, setToggleError] = useState("");
  const period = params.get("period") || "7d";
  const filters = DIMENSIONS.filter((d) => params.has(d)).map((d) => [d, params.get(d) ?? ""] as const);

  /** Period and filters, shared by every request of this page. */
  const range = useMemo(() => {
    const q = new URLSearchParams({ period, tz_offset: String(-new Date().getTimezoneOffset()) });
    for (const [d, v] of filters) q.set(d, v);
    return q.toString();
  }, [params.toString()]);

  const shape = VIEW_REPORT[view];
  const reportUrl = `/v1/apps/${appId}/analytics?${range}&limit=${shape.limit}${shape.dims ? `&dims=${shape.dims}` : ""}`;
  const { data: report, error, loading } = useJson<Report>(reportUrl, tick);

  // Live numbers refresh every 30 seconds.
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

  if (!report.enabled && report.totals.visits === 0 && report.previous.visits === 0 && !filters.length) {
    return (
      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2"><BarChart3 className="size-4" /> Analytics</CardTitle>
          <CardDescription>See who visits this app: every visit and the pages in it, where people came from, countries, devices and browsers.</CardDescription>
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

  const base = `/apps/${appId}/analytics`;
  const search = params.toString() ? `?${params.toString()}` : "";

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3 border-b">
        <nav className="-mb-px flex gap-1 overflow-x-auto [scrollbar-width:none]">
          {VIEWS.map(([v, l]) => (
            <NavLink
              key={v || "overview"}
              to={`${base}${v ? `/${v}` : ""}${search}`}
              end
              className={({ isActive }) => cn("whitespace-nowrap border-b-2 px-3 py-2 text-sm", isActive ? "border-primary font-medium text-foreground" : "border-transparent text-muted-foreground hover:text-foreground")}
            >
              {l}
            </NavLink>
          ))}
        </nav>
        <LiveDot count={report.realtime} />
      </div>

      <div className="flex flex-wrap items-center gap-2">
        <select
          className="h-9 rounded-md border bg-background px-3 text-sm shadow-xs"
          value={period}
          onChange={(e) => setParam("period", e.target.value)}
          aria-label="Period"
        >
          {PERIODS.map(([v, l]) => <option key={v} value={v}>{l}</option>)}
        </select>
        <FilterPicker appId={appId} range={range} onAdd={setParam} />
        {loading && <Loader2 className="size-3.5 animate-spin text-muted-foreground" />}
        {!report.enabled && (
          <span className="ml-auto flex items-center gap-2 text-sm">
            <span className="text-muted-foreground">Analytics is off. These are the visits recorded before.</span>
            <Button type="button" size="sm" disabled={toggling} onClick={() => setEnabled(true)}>Turn on</Button>
          </span>
        )}
      </div>

      {!!filters.length && (
        <div className="flex flex-wrap items-center gap-2 rounded-lg border border-primary/30 bg-primary/5 px-3 py-2 text-sm">
          <span className="text-muted-foreground">Showing only visits where</span>
          {filters.map(([d, v], i) => (
            <span key={d} className="flex items-center gap-2">
              {i > 0 && <span className="text-muted-foreground">and</span>}
              <span className="flex items-center gap-1 rounded-md border bg-card py-0.5 pl-2 pr-1 shadow-xs">
                <span className="text-muted-foreground">{DIM_LABEL[d]} is</span>
                <span className="font-medium">{label(d, v === "(none)" ? null : v)}</span>
                <button type="button" onClick={() => setParam(d, null)} className="rounded p-0.5 text-muted-foreground hover:bg-muted hover:text-foreground" aria-label={`Remove ${DIM_LABEL[d]} filter`}>
                  <X className="size-3.5" />
                </button>
              </span>
            </span>
          ))}
          <button type="button" className="ml-auto text-xs text-muted-foreground underline-offset-2 hover:text-foreground hover:underline" onClick={() => setParams(new URLSearchParams({ period }), { replace: true })}>
            Clear all
          </button>
        </div>
      )}
      {error && <p className="text-sm text-destructive">{error}</p>}

      {view === "" && <OverviewView report={report} onFilter={setParam} />}
      {view === "sessions" && <SessionsView appId={appId} range={range} tick={tick} />}
      {view === "pages" && <PagesView report={report} onFilter={setParam} />}
      {view === "countries" && <CountriesView report={report} onFilter={setParam} />}
      {view === "events" && <EventsView appId={appId} range={range} tick={tick} report={report} onFilter={setParam} />}

      {report.enabled && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border bg-card px-4 py-3 text-sm">
          <p className="text-muted-foreground">No cookies. Visitors are counted with a hash that changes daily. Data stays on this server.</p>
          <Button type="button" size="sm" variant="outline" disabled={toggling} onClick={() => setEnabled(false)}>Turn off analytics</Button>
        </div>
      )}
      {toggleError && <p className="text-sm text-destructive">{toggleError}</p>}
    </div>
  );
}

function LiveDot({ count }: { count: number }) {
  return (
    <span className="flex items-center gap-2 pb-2 text-sm text-muted-foreground">
      <span className="relative flex size-2">
        <span className={cn("absolute inline-flex size-full rounded-full", count > 0 && "animate-ping bg-emerald-400 opacity-75")} />
        <span className={cn("relative inline-flex size-2 rounded-full", count > 0 ? "bg-emerald-500" : "bg-muted-foreground/40")} />
      </span>
      {count} online now
    </span>
  );
}

/** "Filter" button: pick what to filter by, then a value from the top ones. */
function FilterPicker({ appId, range, onAdd }: { appId: string; range: string; onAdd: (dim: string, value: string) => void }) {
  const [open, setOpen] = useState(false);
  const [dim, setDim] = useState<Dim>("source");
  const [value, setValue] = useState("");
  const box = useRef<HTMLDivElement>(null);
  const { data } = useJson<Report>(open ? `/v1/apps/${appId}/analytics?${range}&limit=50&dims=${dim}` : null, 0);
  const options = data?.breakdowns[dim] ?? [];

  useEffect(() => {
    if (!open) return;
    const close = (e: MouseEvent) => { if (box.current && !box.current.contains(e.target as Node)) setOpen(false); };
    document.addEventListener("mousedown", close);
    return () => document.removeEventListener("mousedown", close);
  }, [open]);

  function pick(v: string) {
    onAdd(dim, v);
    setOpen(false);
    setValue("");
  }

  return (
    <div ref={box} className="relative">
      <Button type="button" variant="outline" size="sm" className="h-9" onClick={() => setOpen((o) => !o)}>
        <Filter className="size-4" /> Filter
      </Button>
      {open && (
        <div className="absolute left-0 top-11 z-20 w-80 space-y-3 rounded-lg border bg-popover p-3 text-sm text-popover-foreground shadow-lg">
          <label className="block space-y-1">
            <span className="text-xs text-muted-foreground">Show only visits where</span>
            <select className="h-9 w-full rounded-md border bg-background px-2" value={dim} onChange={(e) => { setDim(e.target.value as Dim); setValue(""); }}>
              {DIMENSIONS.map((d) => <option key={d} value={d}>{DIM_LABEL[d]}</option>)}
            </select>
          </label>
          <form className="flex gap-2" onSubmit={(e) => { e.preventDefault(); if (value.trim()) pick(value.trim()); }}>
            <input className="h-9 min-w-0 flex-1 rounded-md border bg-background px-2" placeholder="is…" value={value} onChange={(e) => setValue(e.target.value)} autoFocus />
            <Button type="submit" size="sm" className="h-9" disabled={!value.trim()}>Add</Button>
          </form>
          <div className="max-h-56 space-y-0.5 overflow-y-auto">
            {options
              .filter((r) => !value || label(dim, r.value).toLowerCase().includes(value.toLowerCase()))
              .map((r) => (
                <button key={r.value ?? "\u0000"} type="button" onClick={() => pick(r.value ?? "(none)")} className="flex w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left hover:bg-muted">
                  <span className="truncate">{label(dim, r.value)}</span>
                  <span className="shrink-0 tabular-nums text-xs text-muted-foreground">{compact(r.visitors)}</span>
                </button>
              ))}
            {data && !options.length && <p className="px-2 py-3 text-center text-xs text-muted-foreground">No values in this period</p>}
          </div>
        </div>
      )}
    </div>
  );
}

// ----------------------------------------------------------------------
// Overview

type Metric = { key: keyof Totals & keyof Point; label: string; format: (n: number) => string; lowerIsBetter?: boolean };
const METRICS: Metric[] = [
  { key: "visitors", label: "Visitors", format: compact },
  { key: "visits", label: "Visits", format: compact },
  { key: "pageviews", label: "Pageviews", format: compact },
  { key: "views_per_visit", label: "Views / visit", format: (n) => n.toFixed(2).replace(/\.?0+$/, "") || "0" },
  { key: "bounce_rate", label: "Bounce rate", format: (n) => `${Math.round(n)}%`, lowerIsBetter: true },
  { key: "visit_duration", label: "Visit duration", format: duration },
];

function Change({ now, before, lowerIsBetter }: { now: number; before: number; lowerIsBetter?: boolean }) {
  if (!before) return <span className="text-xs text-muted-foreground">{now ? "new" : ""}</span>;
  const pct = Math.round(((now - before) / before) * 100);
  if (pct === 0) return <span className="text-xs text-muted-foreground">0%</span>;
  const good = lowerIsBetter ? pct < 0 : pct > 0;
  return <span className={cn("text-xs font-medium", good ? "text-emerald-600 dark:text-emerald-400" : "text-red-600 dark:text-red-400")}>{pct > 0 ? "↑" : "↓"} {Math.abs(pct)}%</span>;
}

function Sparkline({ values, className }: { values: number[]; className?: string }) {
  if (values.length < 2) return <div className="h-7" />;
  const max = Math.max(1, ...values);
  const pts = values.map((v, i) => `${((i / (values.length - 1)) * 100).toFixed(2)},${(28 - (v / max) * 26).toFixed(2)}`).join(" ");
  return (
    <svg viewBox="0 0 100 28" preserveAspectRatio="none" className={cn("h-7 w-full", className)} aria-hidden>
      <polyline points={pts} fill="none" stroke="currentColor" strokeWidth="1.5" vectorEffect="non-scaling-stroke" strokeLinejoin="round" />
    </svg>
  );
}

function OverviewView({ report, onFilter }: { report: Report; onFilter: (d: string, v: string) => void }) {
  const [metric, setMetric] = useState<Metric>(METRICS[0]);
  const empty = report.totals.visits === 0 && report.previous.visits === 0 && !report.filters.length;
  return (
    <div className="space-y-4">
      {empty && report.enabled ? (
        <Card>
          <CardContent className="space-y-2 py-10 text-center text-sm">
            <p className="font-medium">Waiting for the first visit</p>
            <p className="text-muted-foreground">Open the app in a browser. Visits show up here within a few seconds.</p>
          </CardContent>
        </Card>
      ) : (
        <>
          <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
            {METRICS.map((m) => (
              <button
                key={m.key}
                type="button"
                onClick={() => setMetric(m)}
                className={cn("rounded-lg border bg-card p-3 text-left shadow-xs transition-colors hover:bg-muted/40", metric.key === m.key && "border-primary/60 ring-1 ring-primary/30")}
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="text-xs text-muted-foreground">{m.label}</span>
                  <Change now={report.totals[m.key]} before={report.previous[m.key]} lowerIsBetter={m.lowerIsBetter} />
                </div>
                <p className="mt-1 text-2xl font-semibold tabular-nums">{m.format(report.totals[m.key])}</p>
                <Sparkline values={report.timeseries.map((p) => p[m.key])} className={metric.key === m.key ? "text-primary" : "text-muted-foreground/60"} />
              </button>
            ))}
            <div className="rounded-lg border bg-card p-3 shadow-xs">
              <span className="text-xs text-muted-foreground">Custom events</span>
              <p className="mt-1 text-2xl font-semibold tabular-nums">{compact(report.totals.events)}</p>
              <Change now={report.totals.events} before={report.previous.events} />
            </div>
            <div className="rounded-lg border bg-card p-3 shadow-xs">
              <div className="flex items-center justify-between gap-2">
                <span className="text-xs text-muted-foreground">Last 30 minutes</span>
                <span className={cn("size-1.5 rounded-full", report.live.visitors ? "bg-emerald-500" : "bg-muted-foreground/40")} />
              </div>
              <p className="mt-1 text-2xl font-semibold tabular-nums">{report.live.visitors}</p>
              <MinuteBars minutes={report.live.minutes} />
            </div>
          </div>
          <Card className="gap-2 py-4">
            <div className="flex flex-wrap items-center justify-between gap-2 px-4">
              <p className="text-sm font-medium">{metric.label}</p>
              <p className="flex items-center gap-3 text-xs text-muted-foreground">
                <span className="flex items-center gap-1.5"><span className="h-0.5 w-4 rounded-full bg-primary" /> This period</span>
                <span className="flex items-center gap-1.5"><span className="h-0.5 w-4 rounded-full bg-muted-foreground/50" /> Period before</span>
              </p>
            </div>
            <div className="px-2 sm:px-4">
              <Chart points={report.timeseries} previous={report.previous_timeseries} interval={report.interval} metric={metric} />
            </div>
          </Card>
        </>
      )}

      <div className="grid gap-4 lg:grid-cols-2">
        <Breakdown title="Sources" report={report} tabs={[["source", "Sources"], ["referrer", "Referrers"], ["utm_medium", "Medium"], ["utm_campaign", "Campaign"]]} onFilter={onFilter} />
        <Breakdown title="Pages" report={report} tabs={[["page", "Top pages"], ["entry", "Entry pages"], ["exit", "Exit pages"]]} onFilter={onFilter} countLabel={{ page: "Views" }} />
        <Breakdown title="Countries" report={report} tabs={[["country", "Countries"]]} onFilter={onFilter} note={<CountryNote report={report} />} />
        <Breakdown title="Devices" report={report} tabs={[["device", "Devices"]]} onFilter={onFilter} />
        <Breakdown title="Browsers" report={report} tabs={[["browser", "Browsers"], ["browser_version", "Versions"]]} onFilter={onFilter} />
        <Breakdown title="Operating systems" report={report} tabs={[["os", "Systems"], ["os_version", "Versions"]]} onFilter={onFilter} note={<VersionNote />} />
        <Breakdown title="Custom events" report={report} tabs={[["event", "Custom events"]]} onFilter={onFilter} countLabel={{ event: "Events" }} note={<TrackNote />} />
      </div>
    </div>
  );
}

function VersionNote() {
  return <>Versions are known for iOS and Android. Windows and macOS browsers report a fixed number, so their version shows as unknown.</>;
}

function TrackNote() {
  return <>Send your own events from the page: <code className="rounded bg-muted px-1 py-0.5 font-mono text-[11px] text-foreground">lacho.track("signup", {"{ plan: \"pro\" }"})</code></>;
}

function CountryNote({ report }: { report: Report }) {
  if (!report.countries) {
    return <>Countries are off on this server. Turn on <Link to="/settings/analytics" className="underline underline-offset-2 hover:text-foreground">Country lookup</Link> in Host settings.</>;
  }
  if (report.country_database?.startsWith("DBIP")) {
    return <>IP geolocation by <a href="https://db-ip.com" target="_blank" rel="noreferrer" className="underline underline-offset-2 hover:text-foreground">DB-IP</a></>;
  }
  return null;
}

function MinuteBars({ minutes }: { minutes: number[] }) {
  const max = Math.max(1, ...minutes);
  return (
    <div className="flex h-7 items-end gap-px" aria-label="Visitors per minute, last 30 minutes">
      {minutes.map((n, i) => (
        <span key={i} className={cn("flex-1 rounded-sm", n ? "bg-emerald-500/70" : "bg-muted")} style={{ height: `${n ? Math.max(15, (n / max) * 100) : 12}%` }} />
      ))}
    </div>
  );
}

function Chart({ points, previous, interval, metric }: { points: Point[]; previous: Point[]; interval: "hour" | "day"; metric: Metric }) {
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
  const key = metric.key;
  const H = 240, PAD_L = 40, PAD_B = 22, PAD_T = 10;
  const max = Math.max(1, ...points.map((p) => p[key]), ...previous.map((p) => p[key]));
  const nice = (() => {
    const exp = Math.pow(10, Math.floor(Math.log10(max)));
    const step = [1, 2, 2.5, 5, 10].map((m) => m * exp).find((s) => max / s <= 4) || exp * 10;
    return Math.ceil(max / step) * step;
  })();
  const n = points.length;
  const x = (i: number) => PAD_L + (n <= 1 ? 0 : (i / (n - 1)) * (W - PAD_L - 4));
  const y = (v: number) => PAD_T + (1 - v / nice) * (H - PAD_T - PAD_B);
  const path = (ps: Point[]) => ps.slice(0, n).map((p, i) => `${i ? "L" : "M"}${x(i).toFixed(1)},${y(p[key]).toFixed(1)}`).join("");
  const line = path(points);
  const before = path(previous);
  const area = n ? `${line}L${x(n - 1).toFixed(1)},${y(0)}L${x(0).toFixed(1)},${y(0)}Z` : "";
  const fmt = (ts: number, long = false) => {
    const d = new Date(ts * 1000);
    if (interval === "hour") return long ? d.toLocaleString(undefined, { weekday: "short", hour: "numeric", minute: "2-digit" }) : d.toLocaleTimeString(undefined, { hour: "numeric" });
    return d.toLocaleDateString(undefined, long ? { weekday: "short", month: "short", day: "numeric", year: "numeric" } : { month: "short", day: "numeric" });
  };
  const ticks = [0, 0.25, 0.5, 0.75, 1].map((f) => nice * f);
  const every = Math.max(1, Math.ceil(n / Math.max(2, Math.floor(W / 110))));

  function move(e: PointerEvent) {
    const svg = ref.current;
    if (!svg || !n) return;
    const r = svg.getBoundingClientRect();
    const px = ((e.clientX - r.left) / r.width) * W;
    const i = Math.round(((px - PAD_L) / (W - PAD_L - 4)) * (n - 1));
    setHover(Math.max(0, Math.min(n - 1, i)));
  }

  const hp = hover !== null ? points[hover] : null;
  const hb = hover !== null ? previous[hover] : null;
  return (
    <div ref={box} className="relative">
      <svg ref={ref} width={W} height={H} viewBox={`0 0 ${W} ${H}`} className="block max-w-full touch-none select-none" onPointerMove={move} onPointerLeave={() => setHover(null)} role="img" aria-label={`${metric.label} over time`}>
        <defs>
          <linearGradient id="lacho-area" x1="0" x2="0" y1="0" y2="1">
            <stop offset="0%" style={{ stopColor: "var(--color-primary)", stopOpacity: 0.25 }} />
            <stop offset="100%" style={{ stopColor: "var(--color-primary)", stopOpacity: 0 }} />
          </linearGradient>
        </defs>
        {ticks.map((t) => (
          <g key={t}>
            <line x1={PAD_L} x2={W} y1={y(t)} y2={y(t)} className="stroke-border" strokeDasharray={t ? "3 4" : undefined} />
            <text x={PAD_L - 8} y={y(t) + 3.5} textAnchor="end" className="fill-muted-foreground text-[11px] tabular-nums">{metric.format(t)}</text>
          </g>
        ))}
        {points.map((p, i) => (i % every === 0 ? (
          <text key={p.ts} x={x(i)} y={H - 5} textAnchor={i === 0 ? "start" : "middle"} className="fill-muted-foreground text-[11px]">{fmt(p.ts)}</text>
        ) : null))}
        <path d={before} fill="none" className="stroke-muted-foreground/45" strokeWidth="1.5" strokeDasharray="4 4" strokeLinejoin="round" />
        <path d={area} fill="url(#lacho-area)" />
        <path d={line} fill="none" className="stroke-primary" strokeWidth="2" strokeLinejoin="round" strokeLinecap="round" />
        {hp && hover !== null && (
          <>
            <line x1={x(hover)} x2={x(hover)} y1={PAD_T} y2={y(0)} className="stroke-muted-foreground/40" />
            <circle cx={x(hover)} cy={y(hp[key])} r="4" className="fill-background stroke-primary" strokeWidth="2" />
          </>
        )}
      </svg>
      {hp && hover !== null && (
        <div
          className="pointer-events-none absolute top-0 z-10 -translate-x-1/2 rounded-md border bg-popover px-3 py-2 text-xs text-popover-foreground shadow-md"
          style={{ left: Math.min(Math.max(x(hover), 80), W - 80) }}
        >
          <p className="font-medium">{fmt(hp.ts, true)}</p>
          <p className="mt-1 tabular-nums"><span className="text-muted-foreground">{metric.label}</span> {metric.format(hp[key])}</p>
          {hb && <p className="tabular-nums text-muted-foreground">Before: {fmt(hb.ts, true)} · {metric.format(hb[key])}</p>}
        </div>
      )}
    </div>
  );
}

// ----------------------------------------------------------------------
// Breakdown card: rows are information; the funnel button filters.

function Breakdown({
  title, report, tabs, onFilter, countLabel = {}, note,
}: {
  title: string;
  report: Report;
  tabs: [Dim, string][];
  onFilter: (dim: string, value: string) => void;
  countLabel?: Partial<Record<Dim, string>>;
  note?: ReactNode;
}) {
  const [tab, setTab] = useState<Dim>(tabs[0][0]);
  const rows = report.breakdowns[tab] || [];
  const total = rows.reduce((a, r) => a + r.visitors, 0);
  const top = Math.max(1, ...rows.map((r) => r.visitors));
  const filtered = report.filters.some((f) => f.dimension === tab);
  return (
    <Card className="gap-3">
      <CardHeader className="space-y-2">
        <CardTitle className="text-sm">{title}</CardTitle>
        {tabs.length > 1 && (
          <div className="-mx-2 flex flex-wrap gap-1">
            {tabs.map(([d, l]) => (
              <button key={d} type="button" onClick={() => setTab(d)} className={cn("rounded-md px-2 py-1 text-xs", tab === d ? "bg-muted font-medium text-foreground" : "text-muted-foreground hover:text-foreground")}>
                {l}
              </button>
            ))}
          </div>
        )}
      </CardHeader>
      <CardContent className="space-y-1">
        <div className="flex justify-between px-2 pb-1 text-[11px] font-medium uppercase tracking-wider text-muted-foreground">
          <span>{DIM_LABEL[tab]}</span>
          <span className="flex gap-4"><span className="w-20 text-right">Visitors</span>{countLabel[tab] && <span className="w-12 text-right">{countLabel[tab]}</span>}<span className="w-6" /></span>
        </div>
        {!rows.length && <p className="px-2 py-6 text-center text-sm text-muted-foreground">No data yet</p>}
        {rows.map((r) => (
          <div key={r.value ?? "\u0000none"} className="group relative flex items-center justify-between gap-3 overflow-hidden rounded-md px-2 py-1.5 text-sm">
            <span className="absolute inset-y-0 left-0 rounded-md bg-primary/10" style={{ width: `${(r.visitors / top) * 100}%` }} />
            <span className="relative min-w-0 truncate">{label(tab, r.value)}</span>
            <span className="relative flex shrink-0 items-center gap-4 tabular-nums">
              <span className="w-20 text-right"><span className="font-medium">{compact(r.visitors)}</span> <span className="inline-block w-8 text-[11px] text-muted-foreground">{total ? Math.round((r.visitors / total) * 100) : 0}%</span></span>
              {countLabel[tab] && <span className="w-12 text-right text-muted-foreground">{compact(r.count)}</span>}
              <span className="w-6">
                {!filtered && (
                  <button
                    type="button"
                    title={`Show only visits where ${DIM_LABEL[tab].toLowerCase()} is ${label(tab, r.value)}`}
                    onClick={() => onFilter(tab, r.value ?? "(none)")}
                    className="rounded p-1 text-muted-foreground opacity-0 hover:bg-muted hover:text-foreground focus-visible:opacity-100 group-hover:opacity-100"
                  >
                    <Filter className="size-3.5" />
                  </button>
                )}
              </span>
            </span>
          </div>
        ))}
        {note && <p className="px-2 pt-2 text-xs text-muted-foreground">{note}</p>}
      </CardContent>
    </Card>
  );
}

// ----------------------------------------------------------------------
// Sessions

const KINDS = [
  ["all", "All"],
  ["engaged", "Engaged"],
  ["bounced", "Bounced"],
  ["events", "With events"],
] as const;

function SessionsView({ appId, range, tick }: { appId: string; range: string; tick: number }) {
  const [kind, setKind] = useState<(typeof KINDS)[number][0]>("all");
  const [extra, setExtra] = useState<Session[]>([]);
  const [cursor, setCursor] = useState<string | null>(null);
  const [more, setMore] = useState(false);
  const { data, error, loading } = useJson<Sessions>(`/v1/apps/${appId}/analytics/sessions?${range}&kind=${kind}&limit=50`, tick);
  useEffect(() => { setExtra([]); setCursor(data?.cursor ?? null); }, [data]);

  async function loadMore() {
    if (!cursor) return;
    setMore(true);
    try {
      const next = await v1.get<Sessions>(`/v1/apps/${appId}/analytics/sessions?${range}&kind=${kind}&limit=50&before=${encodeURIComponent(cursor)}`);
      setExtra((e) => [...e, ...next.items]);
      setCursor(next.cursor);
    } finally {
      setMore(false);
    }
  }

  const items = [...(data?.items ?? []), ...extra];
  let lastDay = "";
  return (
    <Card className="gap-0 py-0">
      <div className="flex flex-wrap items-center gap-1 border-b p-2">
        {KINDS.map(([k, l]) => (
          <button key={k} type="button" onClick={() => setKind(k)} className={cn("rounded-md px-3 py-1.5 text-sm", kind === k ? "bg-muted font-medium" : "text-muted-foreground hover:text-foreground")}>
            {l} <span className="ml-1 tabular-nums text-xs text-muted-foreground">{data ? compact(data.counts[k]) : ""}</span>
          </button>
        ))}
        {loading && <Loader2 className="ml-2 size-3.5 animate-spin text-muted-foreground" />}
      </div>
      {error && <p className="p-4 text-sm text-destructive">{error}</p>}
      {data && !items.length && <p className="px-4 py-12 text-center text-sm text-muted-foreground">No visits in this period</p>}
      <div className="divide-y">
        {items.map((s) => {
          const d = day(s.start);
          const header = d !== lastDay;
          lastDay = d;
          return (
            <div key={s.id}>
              {header && <p className="bg-muted/40 px-4 py-1.5 text-xs font-medium text-muted-foreground">{d}</p>}
              <SessionRow s={s} />
            </div>
          );
        })}
      </div>
      {cursor && (
        <div className="border-t p-3 text-center">
          <Button type="button" variant="outline" size="sm" disabled={more} onClick={loadMore}>
            {more && <Loader2 className="size-4 animate-spin" />} Load more
          </Button>
        </div>
      )}
    </Card>
  );
}

function SessionRow({ s }: { s: Session }) {
  const [open, setOpen] = useState(false);
  const pages = s.steps.filter((x) => x.name === "pageview");
  const path = pages.map((p) => p.path);
  const bounced = s.pageviews <= 1 && s.events === 0;
  return (
    <div>
      <button type="button" onClick={() => setOpen((o) => !o)} className="flex w-full flex-wrap items-start gap-x-3 gap-y-2 px-4 py-3 text-left hover:bg-muted/40">
        <span className="mt-0.5 text-muted-foreground">{open ? <ChevronDown className="size-4" /> : <ChevronRight className="size-4" />}</span>
        <span className="min-w-0 flex-1 space-y-1">
          <span className="flex flex-wrap items-center gap-x-3 gap-y-1">
            <span className="font-medium">{visitorName(s.visitor)}</span>
            <span className="flex items-center gap-1.5 whitespace-nowrap text-xs text-muted-foreground">
              <span title={countryName(s.country)}>{flag(s.country) || "🌐"}</span>
              <DeviceIcon device={s.device} />
              <span>{s.browser_version ?? s.browser ?? "Unknown browser"}</span>
              <span>·</span>
              <span>{s.os_version ?? s.os ?? "Unknown OS"}</span>
            </span>
          </span>
          <span className="flex min-w-0 items-center gap-1 truncate text-xs text-muted-foreground">
            {path.slice(0, 4).map((p, i) => (
              <span key={i} className="flex min-w-0 items-center gap-1">
                {i > 0 && <span>→</span>}
                <span className="truncate font-mono text-foreground/80">{p}</span>
              </span>
            ))}
            {path.length > 4 && <span>→ +{path.length - 4} more</span>}
          </span>
        </span>
        <span className="flex w-full shrink-0 flex-wrap items-center gap-x-3 gap-y-1 pl-7 text-xs sm:w-auto sm:flex-col sm:items-end sm:pl-0">
          <span className="tabular-nums text-muted-foreground">{clock(s.start)}</span>
          <span className="flex items-center gap-2 text-muted-foreground">
            <span>{s.pageviews} page{s.pageviews === 1 ? "" : "s"}</span>
            {s.events > 0 && <span>{s.events} event{s.events === 1 ? "" : "s"}</span>}
            <span>{bounced ? "bounced" : duration(s.end - s.start)}</span>
          </span>
          <span className="rounded bg-muted px-1.5 py-0.5 text-foreground/80">{s.source ?? "Direct"}</span>
        </span>
      </button>
      {open && (
        <div className="space-y-3 bg-muted/20 px-11 pb-4 pt-1 text-sm">
          <div className="grid gap-x-6 gap-y-1 text-xs sm:grid-cols-3">
            <Fact k="Country" v={`${flag(s.country)} ${countryName(s.country)}`} />
            <Fact k="Device" v={s.device ?? "Unknown"} />
            <Fact k="Browser" v={s.browser_version ?? s.browser ?? "Unknown"} />
            <Fact k="OS" v={s.os_version ?? s.os ?? "Unknown"} />
            <Fact k="Source" v={s.source ?? "Direct"} />
            <Fact k="Referrer" v={s.referrer ?? "None"} />
            {s.utm_medium && <Fact k="UTM medium" v={s.utm_medium} />}
            {s.utm_campaign && <Fact k="UTM campaign" v={s.utm_campaign} />}
          </div>
          <ol className="relative space-y-2 border-l pl-4">
            {s.steps.map((x, i) => (
              <li key={i} className="relative">
                <span className={cn("absolute -left-[21px] top-1.5 size-2 rounded-full", x.name === "pageview" ? "bg-primary" : "bg-amber-500")} />
                <span className="flex flex-wrap items-baseline gap-x-3">
                  <span className="w-16 shrink-0 tabular-nums text-xs text-muted-foreground">+{duration(x.ts - s.start)}</span>
                  {x.name === "pageview" ? (
                    <span className="font-mono text-xs">{x.path}</span>
                  ) : (
                    <span className="text-xs">
                      <span className="font-medium">{x.name}</span> <span className="text-muted-foreground">on</span> <span className="font-mono">{x.path}</span>
                      {x.props && <span className="ml-2 font-mono text-muted-foreground">{JSON.stringify(x.props)}</span>}
                    </span>
                  )}
                </span>
              </li>
            ))}
          </ol>
        </div>
      )}
    </div>
  );
}

function Fact({ k, v }: { k: string; v: string }) {
  return (
    <p className="flex min-w-0 gap-2"><span className="w-24 shrink-0 text-muted-foreground">{k}</span><span className="truncate">{v}</span></p>
  );
}

// ----------------------------------------------------------------------
// Pages, countries, events

function PagesView({ report, onFilter }: { report: Report; onFilter: (d: string, v: string) => void }) {
  const pages = report.breakdowns.page ?? [];
  const entries = new Map((report.breakdowns.entry ?? []).map((r) => [r.value, r.count]));
  const exits = new Map((report.breakdowns.exit ?? []).map((r) => [r.value, r.count]));
  const top = Math.max(1, ...pages.map((r) => r.visitors));
  return (
    <Card className="gap-0 py-0">
      <table className="w-full text-sm">
        <thead>
          <tr className="border-b text-left text-[11px] uppercase tracking-wider text-muted-foreground">
            <th className="px-4 py-2 font-medium">Page</th>
            <th className="w-24 px-2 py-2 text-right font-medium">Visitors</th>
            <th className="w-24 px-2 py-2 text-right font-medium">Views</th>
            <th className="hidden w-24 px-2 py-2 text-right font-medium sm:table-cell">Entries</th>
            <th className="hidden w-24 px-2 py-2 text-right font-medium sm:table-cell">Exits</th>
            <th className="w-10" />
          </tr>
        </thead>
        <tbody>
          {pages.map((r) => (
            <tr key={r.value ?? ""} className="group border-b last:border-0">
              <td className="relative px-4 py-2">
                <span className="absolute inset-y-1 left-2 rounded bg-primary/10" style={{ width: `calc(${(r.visitors / top) * 100}% - 0.5rem)` }} />
                <span className="relative font-mono text-xs">{r.value}</span>
              </td>
              <td className="px-2 py-2 text-right tabular-nums font-medium">{compact(r.visitors)}</td>
              <td className="px-2 py-2 text-right tabular-nums text-muted-foreground">{compact(r.count)}</td>
              <td className="hidden px-2 py-2 text-right tabular-nums text-muted-foreground sm:table-cell">{compact(entries.get(r.value) ?? 0)}</td>
              <td className="hidden px-2 py-2 text-right tabular-nums text-muted-foreground sm:table-cell">{compact(exits.get(r.value) ?? 0)}</td>
              <td className="px-2">
                {r.value && (
                  <button type="button" title={`Show only visits that saw ${r.value}`} onClick={() => onFilter("page", r.value!)} className="rounded p-1 text-muted-foreground opacity-0 hover:bg-muted hover:text-foreground group-hover:opacity-100">
                    <Filter className="size-3.5" />
                  </button>
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {!pages.length && <p className="px-4 py-12 text-center text-sm text-muted-foreground">No page views in this period</p>}
    </Card>
  );
}

function CountriesView({ report, onFilter }: { report: Report; onFilter: (d: string, v: string) => void }) {
  const rows = report.breakdowns.country ?? [];
  const total = rows.reduce((a, r) => a + r.visitors, 0);
  const top = Math.max(1, ...rows.map((r) => r.visitors));
  return (
    <Card className="gap-0 py-0">
      <div className="divide-y">
        {rows.map((r) => (
          <div key={r.value ?? ""} className="group flex items-center gap-3 px-4 py-2.5 text-sm">
            <span className="w-6 text-center text-lg leading-none">{flag(r.value) || "🌐"}</span>
            <span className="w-44 shrink-0 truncate">{countryName(r.value)}</span>
            <span className="relative h-2 flex-1 overflow-hidden rounded-full bg-muted">
              <span className="absolute inset-y-0 left-0 rounded-full bg-primary/70" style={{ width: `${(r.visitors / top) * 100}%` }} />
            </span>
            <span className="w-16 text-right tabular-nums font-medium">{compact(r.visitors)}</span>
            <span className="w-12 text-right tabular-nums text-xs text-muted-foreground">{total ? Math.round((r.visitors / total) * 100) : 0}%</span>
            <button type="button" title={`Show only visits from ${countryName(r.value)}`} onClick={() => onFilter("country", r.value ?? "(none)")} className="rounded p-1 text-muted-foreground opacity-0 hover:bg-muted hover:text-foreground group-hover:opacity-100">
              <Filter className="size-3.5" />
            </button>
          </div>
        ))}
      </div>
      {!rows.length && <p className="px-4 py-12 text-center text-sm text-muted-foreground">No visits in this period</p>}
      <p className="border-t px-4 py-3 text-xs text-muted-foreground"><CountryNote report={report} /></p>
    </Card>
  );
}

function EventsView({ appId, range, tick, report, onFilter }: { appId: string; range: string; tick: number; report: Report; onFilter: (d: string, v: string) => void }) {
  const { data } = useJson<{ items: RecentEvent[] }>(`/v1/apps/${appId}/analytics/events?${range}&limit=100`, tick);
  const items = data?.items ?? [];
  return (
    <div className="space-y-4">
      <Breakdown title="Custom events" report={report} tabs={[["event", "Custom events"]]} onFilter={onFilter} countLabel={{ event: "Events" }} note={<TrackNote />} />
      <Card className="gap-0 py-0">
        <p className="border-b px-4 py-3 text-sm font-medium">Latest events</p>
        <div className="divide-y">
          {items.map((e, i) => (
            <div key={`${e.session}-${e.ts}-${i}`} className="flex flex-wrap items-center gap-x-4 gap-y-1 px-4 py-2.5 text-sm">
              <span className="w-24 shrink-0 tabular-nums text-xs text-muted-foreground">{day(e.ts) === "Today" ? clock(e.ts) : `${day(e.ts)} ${clock(e.ts)}`}</span>
              <span className="font-medium">{e.name}</span>
              <span className="font-mono text-xs text-muted-foreground">{e.path}</span>
              {e.props && <span className="font-mono text-xs text-muted-foreground">{JSON.stringify(e.props)}</span>}
              <span className="ml-auto flex items-center gap-1.5 text-xs text-muted-foreground">
                {visitorName(e.visitor)} <span>{flag(e.country)}</span> <DeviceIcon device={e.device} />
              </span>
            </div>
          ))}
        </div>
        {data && !items.length && (
          <div className="space-y-2 px-4 py-10 text-center text-sm text-muted-foreground">
            <p>No custom events in this period.</p>
            <p className="text-xs"><TrackNote /></p>
          </div>
        )}
      </Card>
    </div>
  );
}
