import { ArrowLeft, Check, ChevronRight, Copy, ExternalLink, Eye, EyeOff, FolderUp, Github, Globe, Loader2, MoreHorizontal, Plus, Rocket, RotateCcw, Trash2 } from "lucide-react";
import { FormEvent, useEffect, useRef, useState } from "react";
import { NavLink, Outlet, useNavigate, useOutletContext, useParams } from "react-router-dom";
import type { ShellContext } from "@/components/layout/shell";
import {
  AlertDialog, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Button, buttonVariants } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Backups } from "@/components/backups";
import { ADDON_CATALOG, catalogEntry, catalogLabel, type AddonKind, type CatalogEntry } from "@/lib/addon-catalog";
import { folderTarGz } from "@/lib/archive";
import { v1 } from "@/lib/api";
import { bytes, cn, message } from "@/lib/utils";

type AppDetail = {
  id: string;
  name: string;
  status: string;
  url?: string;
  kind?: string;
  snapshot?: boolean;
  server?: string | null;
  ui?: string | null;
  git?: { repo?: string; branch?: string; root?: string | null; autodeploy?: boolean } | null;
  addons?: { kind: string }[];
  /** Live release runs a guest. Static files have none. */
  runtime?: boolean;
};
type AppCtx = ShellContext & { app: AppDetail | null; reload: () => void; githubOn: boolean };

const GROUPS = [
  ["App", [["", "Overview"], ["analytics", "Analytics"], ["deployments", "Deployments"], ["logs", "Logs"]]],
  ["Configure", [["env", "Environment"], ["domains", "Domains"], ["addons", "Addons"]]],
  ["Access", [["keys", "API keys"]]],
  ["Manage", [["settings", "Settings"]]],
] as const;

export function AppLayout() {
  const parent = useOutletContext<ShellContext>();
  const { appId = "" } = useParams();
  const [app, setApp] = useState<AppDetail | null>(null);
  const [error, setError] = useState("");
  const [info, setInfo] = useState("");
  const [deploying, setDeploying] = useState(false);
  const [restarting, setRestarting] = useState(false);
  const [githubOn, setGithubOn] = useState(false);
  const menu = useRef<HTMLDetailsElement>(null);

  useEffect(() => {
    if (!parent.orgId) return;
    v1.get<{ configured?: boolean }>(`/v1/orgs/${parent.orgId}/github`)
      .then((status) => setGithubOn(status.configured === true))
      .catch(() => setGithubOn(false));
  }, [parent.orgId]);

  function reload() {
    return v1.get<AppDetail>(`/v1/apps/${appId}`).then(setApp).catch((e) => setError(message(e)));
  }
  useEffect(() => { reload(); }, [appId]);

  async function redeploy() {
    menu.current?.removeAttribute("open");
    setDeploying(true);
    setError("");
    try {
      await v1.send("POST", `/v1/apps/${appId}/deploys`, {});
      setInfo("Deploy started.");
    } catch (e) {
      setError(message(e));
    } finally {
      setDeploying(false);
    }
  }

  async function restart() {
    menu.current?.removeAttribute("open");
    setRestarting(true);
    setError("");
    try {
      await v1.send("POST", `/v1/apps/${appId}/restart`);
      setInfo("");
    } catch (e) {
      setError(message(e));
    } finally {
      setRestarting(false);
    }
  }

  const item = "flex w-full items-center rounded-md px-2 py-1.5 text-left text-sm";

  return (
    <div className="space-y-6">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <h1 className="text-2xl font-semibold tracking-tight">{app?.name || appId}</h1>
        <div className="flex flex-wrap gap-2">
          {app?.url && (
            <a href={app.url} target="_blank" rel="noreferrer" className={cn(buttonVariants({ variant: "outline" }))}>
              <ExternalLink className="size-4" /> Open
            </a>
          )}
          {(!!(app?.git && githubOn) || !!app?.runtime) && (
            <details ref={menu} className="relative">
              <summary className={cn(buttonVariants({ variant: "outline" }), "cursor-pointer list-none [&::-webkit-details-marker]:hidden")}>
                <MoreHorizontal className="size-4" /> Actions
              </summary>
              <div className="absolute right-0 z-20 mt-1 w-48 rounded-md border bg-popover p-1 text-popover-foreground shadow-md">
                {app?.git && githubOn && (
                  <button type="button" className="flex w-full items-center gap-2 rounded-sm px-2 py-1.5 text-left text-sm hover:bg-accent disabled:opacity-50" disabled={deploying} onClick={redeploy}>
                    {deploying ? <Loader2 className="size-4 animate-spin" /> : <Rocket className="size-4" />} Redeploy
                  </button>
                )}
                {app?.runtime && (
                  <button type="button" className="flex w-full items-center gap-2 rounded-sm px-2 py-1.5 text-left text-sm hover:bg-accent disabled:opacity-50" disabled={restarting} onClick={restart}>
                    {restarting ? <Loader2 className="size-4 animate-spin" /> : <RotateCcw className="size-4" />} Restart runtime
                  </button>
                )}
              </div>
            </details>
          )}
        </div>
      </div>
      {error && <p className="text-sm text-destructive">{error}</p>}
      {info && <p className="text-sm text-muted-foreground">{info}</p>}
      {app && (
        <div className="md:grid md:grid-cols-[11rem_minmax(0,1fr)] md:items-start md:gap-6">
          <aside className="md:sticky md:top-0">
            <nav className="rounded-lg border bg-card p-2 shadow-sm">
              {GROUPS.map(([title, links], gi) => (
                <div key={title}>
                  <div className={cn("px-2 pb-1.5 text-[11px] font-medium uppercase tracking-wider text-muted-foreground", gi === 0 ? "pt-1" : "mt-3")}>{title}</div>
                  {links.map(([path, label]) => (
                    <NavLink key={path || "overview"} to={path ? `/apps/${appId}/${path}` : `/apps/${appId}`} end={path === ""} className={({ isActive }) => cn(item, isActive ? "bg-muted font-medium text-foreground" : "text-muted-foreground hover:bg-muted/60 hover:text-foreground")}>
                      {label}
                    </NavLink>
                  ))}
                </div>
              ))}
            </nav>
          </aside>
          <div className="min-w-0">
            <Outlet context={{ ...parent, app, reload, githubOn } satisfies AppCtx} />
          </div>
        </div>
      )}
    </div>
  );
}

export function Overview() {
  const { appId = "" } = useParams();
  const { app, githubOn } = useOutletContext<AppCtx>();
  const usage = useAppUsage(appId);
  const git = githubOn ? app?.git : null;
  const addon = app?.addons?.[0];
  return (
    <div className="space-y-4">
      <Card>
        <CardHeader><CardTitle>Overview</CardTitle></CardHeader>
        <CardContent className="grid gap-4 text-sm sm:grid-cols-2">
          <div>
            <p className="text-muted-foreground">Status</p>
            <p className="mt-1"><span className="rounded-md bg-muted px-2 py-0.5 text-xs capitalize">{app?.status}</span></p>
          </div>
          <div>
            <p className="text-muted-foreground">Addons</p>
            <p className="mt-1">
              <NavLink to={`/apps/${appId}/addons`} className="inline-flex items-center gap-2 text-primary hover:underline">
                {addon?.kind === "sqlite" && <img src="/brand/sqlite.svg" alt="" className="h-4 w-4" />}
                {addon ? catalogLabel(addon.kind) : "None"}
              </NavLink>
            </p>
          </div>
          <div className="sm:col-span-2">
            <p className="text-muted-foreground">URL</p>
            {app?.url ? <a href={app.url} target="_blank" rel="noreferrer" className="mt-1 block break-all font-mono text-xs text-primary hover:underline">{app.url}</a> : <p className="mt-1 text-muted-foreground">—</p>}
          </div>
        </CardContent>
      </Card>
      <Card>
        <CardHeader>
          <CardTitle>Usage</CardTitle>
          <CardDescription>Live memory of the app and its addons, added together.</CardDescription>
        </CardHeader>
        <CardContent className="grid gap-4 text-sm sm:grid-cols-2">
          <div><p className="text-muted-foreground">Isolate</p><p className="mt-1">{usage == null ? "—" : usage.running ? "Running" : "Sleeping"}</p></div>
          <div>
            <p className="text-muted-foreground">Memory</p>
            <p className="mt-1 font-mono text-xs">{usage == null ? "—" : bytes(usage.memory_bytes)}</p>
            {!!usage?.memory_parts.length && (
              <p className="mt-1 text-xs text-muted-foreground">{usage.memory_parts.map((p) => `${partLabel(p.kind)} ${bytes(p.memory_bytes)}`).join(" · ")}</p>
            )}
          </div>
        </CardContent>
      </Card>
      <Card>
        <CardHeader>
          <CardTitle>Source</CardTitle>
          <CardDescription>Change this in Settings. The next build uses it.</CardDescription>
        </CardHeader>
        <CardContent className="grid gap-4 text-sm sm:grid-cols-2">
          <div>
            <p className="text-muted-foreground">From</p>
            <p className="mt-1 font-mono text-xs">{git?.repo ? `${git.repo} @ ${git.branch}` : "Folder snapshot"}</p>
          </div>
          <div>
            <p className="text-muted-foreground">Snapshot</p>
            <p className="mt-1">{app?.snapshot ? "Stored" : "None"}</p>
          </div>
          <div>
            <p className="text-muted-foreground">Server</p>
            <p className="mt-1 font-mono text-xs">{app?.server || "—"}</p>
          </div>
          <div>
            <p className="text-muted-foreground">Web</p>
            <p className="mt-1 font-mono text-xs">{app?.ui || "—"}</p>
          </div>
        </CardContent>
      </Card>
    </div>
  );
}

const UPLOAD_MAX = 64 * 1024 * 1024;

export function Deployments() {
  const { appId = "" } = useParams();
  const { app, reload, githubOn } = useOutletContext<AppCtx>();
  const folder = useRef<HTMLInputElement>(null);
  const [items, setItems] = useState<{ id: string; status: string; created_at?: string; source?: string; error_message?: string; build_log?: string }[]>([]);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const git = !!app?.git && githubOn;

  function load(quiet = false) {
    if (!quiet) setPending(true);
    v1.get<{ items: typeof items }>(`/v1/apps/${appId}/deploys`).then((r) => setItems(r.items)).catch((e) => setError(message(e))).finally(() => { if (!quiet) setPending(false); });
  }
  useEffect(() => { load(); }, [appId]);
  const watching = items.some((d) => d.status === "building" || d.status === "queued");
  useEffect(() => {
    if (!watching) return;
    const t = setInterval(() => load(true), 1000);
    return () => clearInterval(t);
  }, [appId, watching]);

  async function redeploy() {
    setPending(true);
    setError("");
    try {
      await v1.send("POST", `/v1/apps/${appId}/deploys`, {});
      load();
    } catch (e) {
      setError(message(e));
      setPending(false);
    }
  }

  async function buildAgain() {
    setPending(true);
    setError("");
    try {
      await v1.send("POST", `/v1/apps/${appId}/deploys`, { source: { type: "snapshot" } });
      load();
    } catch (e) {
      setError(message(e));
      setPending(false);
    }
  }

  async function uploadFolder(list: FileList | null) {
    const files = Array.from(list ?? []);
    if (!files.length) return;
    setPending(true);
    setError("");
    try {
      const archive = await folderTarGz(files);
      if (archive.size > UPLOAD_MAX) {
        setError("That folder is larger than 64 MB. Deploy it with lacho deploy.");
        setPending(false);
        return;
      }
      const res = await fetch(`/api/apps/${appId}/deploys/upload`, { method: "POST", body: archive, credentials: "same-origin" });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(data?.error?.message || "Upload failed");
      await reload();
      load();
    } catch (e) {
      setError(message(e));
      setPending(false);
    }
  }

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-sm font-medium">Deployments</h2>
          <p className="text-xs text-muted-foreground">{git ? "Redeploy fetches the repository." : "Upload replaces the snapshot. Build again builds the one already stored."}</p>
        </div>
        {git ? (
          <Button disabled={pending} onClick={redeploy}>
            {pending ? <Loader2 className="size-4 animate-spin" /> : <Rocket className="size-4" />}
            {pending ? "Deploying…" : "Redeploy"}
          </Button>
        ) : (
          <div className="flex gap-2">
            <input ref={folder} className="hidden" type="file" multiple {...{ webkitdirectory: "", directory: "" }} onChange={(e) => { uploadFolder(e.target.files); e.target.value = ""; }} />
            <Button type="button" variant="outline" disabled={pending} onClick={() => folder.current?.click()}>
              <FolderUp className="size-4" /> Upload
            </Button>
            <Button type="button" disabled={pending || !app?.snapshot} onClick={buildAgain}>
              {pending ? <Loader2 className="size-4 animate-spin" /> : <RotateCcw className="size-4" />}
              Build again
            </Button>
          </div>
        )}
      </div>
      {error && <p className="text-sm text-destructive">{error}</p>}
      <Card>
        <CardHeader>
          <CardTitle>Deploy history</CardTitle>
          <CardDescription>{git ? "Builds fetched from the repository." : "Builds of the stored folder snapshot."}</CardDescription>
        </CardHeader>
        <CardContent>
          {!items.length && <p className="text-sm text-muted-foreground">{pending ? "Loading…" : git ? "No deploys yet. Redeploy fetches the repository." : "No deploys yet. Upload a folder to store a snapshot and build it."}</p>}
          {!!items.length && (
            <ul className="divide-y rounded-lg border">
              {items.map((d) => (
                <li key={d.id} className="flex flex-wrap items-start justify-between gap-2 px-3 py-2.5 text-sm">
                  <div className="min-w-0 flex-1">
                    <p className="font-mono text-xs text-muted-foreground">{d.id.slice(0, 8)} · {d.created_at}</p>
                    <p className="mt-0.5 truncate text-xs">{d.source}</p>
                    {d.error_message && <p className="mt-1.5 text-xs text-destructive">{d.error_message}</p>}
                    {d.build_log && (d.status === "building" || d.status === "queued") && (
                      <pre ref={(el) => { if (el) el.scrollTop = el.scrollHeight; }} className="mt-1.5 max-h-64 overflow-auto whitespace-pre-wrap rounded-md bg-muted/60 p-2 font-mono text-[11px]">{d.build_log}</pre>
                    )}
                    {d.build_log && d.status !== "building" && d.status !== "queued" && <details className="mt-1"><summary className="cursor-pointer text-[11px] text-muted-foreground">Build log</summary><pre className="mt-1 max-h-48 overflow-auto whitespace-pre-wrap rounded-md bg-muted/60 p-2 font-mono text-[11px]">{d.build_log}</pre></details>}
                  </div>
                  <span className="rounded-md bg-muted px-2 py-0.5 text-xs capitalize">{d.status}</span>
                </li>
              ))}
            </ul>
          )}
        </CardContent>
      </Card>
    </div>
  );
}

export function Logs() {
  const { appId = "" } = useParams();
  const [lines, setLines] = useState<{ ts: number; level: string; msg: string }[]>([]);
  const [pending, setPending] = useState(false);
  const [follow, setFollow] = useState(true);
  const el = useRef<HTMLPreElement>(null);

  async function refresh() {
    setPending(true);
    try {
      const r = await v1.get<{ items: { ts: number; level: string; msg: string }[] }>(`/v1/apps/${appId}/logs?limit=500`);
      setLines(r.items);
    } finally {
      setPending(false);
    }
  }
  useEffect(() => { refresh(); }, [appId]);
  useEffect(() => { if (follow && el.current) el.current.scrollTop = el.current.scrollHeight; }, [lines, follow]);

  return (
    <Card>
      <CardHeader className="flex flex-row items-start justify-between gap-3 space-y-0">
        <div>
          <CardTitle>Runtime logs</CardTitle>
          <CardDescription>Newest at the bottom.</CardDescription>
        </div>
        <div className="flex items-center gap-2">
          {!!lines.length && <span className="text-xs text-muted-foreground">{follow ? "Following" : "Paused"}</span>}
          <Button type="button" variant="outline" size="sm" disabled={pending} onClick={refresh}>
            {pending && <Loader2 className="size-4 animate-spin" />} Refresh
          </Button>
        </div>
      </CardHeader>
      <CardContent>
        {!lines.length && <p className="text-sm text-muted-foreground">No logs yet. Hit the app, then refresh.</p>}
        {!!lines.length && (
          <pre ref={el} className="max-h-[28rem] overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-3 font-mono text-[11px] leading-relaxed" onScroll={(e) => {
            const node = e.currentTarget;
            setFollow(node.scrollHeight - node.scrollTop - node.clientHeight < 48);
          }}>
            {lines.map((line, i) => `${new Date(line.ts * 1000).toISOString().slice(11, 19)} [${line.level}] ${line.msg}\n`).join("") || null}
            <span className="hidden">{lines.length}</span>
          </pre>
        )}
      </CardContent>
    </Card>
  );
}

export function Environment() {
  const { appId = "" } = useParams();
  const [items, setItems] = useState<{ key: string; value?: string; revealed?: boolean }[]>([]);
  const [rows, setRows] = useState<{ id: string; key: string; value: string }[]>([]);
  const [error, setError] = useState("");
  const [info, setInfo] = useState("");
  const [pending, setPending] = useState(false);

  function load() {
    v1.get<{ items: { key: string; value?: string }[] }>(`/v1/apps/${appId}/env?reveal=true`).then((r) => setItems(r.items.map((i) => ({ ...i, revealed: false })))).catch((e) => setError(message(e)));
  }
  useEffect(load, [appId]);

  async function save() {
    const set: Record<string, string> = {};
    for (const row of items) if (row.value != null) set[row.key] = row.value;
    for (const row of rows) {
      if (!row.key.trim()) continue;
      set[row.key.trim()] = row.value;
    }
    if (!Object.keys(set).length && !rows.length) return;
    setPending(true);
    setError("");
    try {
      await v1.send("PATCH", `/v1/apps/${appId}/env`, { set });
      setRows([]);
      setInfo("Saved.");
      load();
    } catch (e) {
      setError(message(e));
    } finally {
      setPending(false);
    }
  }

  async function remove(key: string) {
    setPending(true);
    try {
      await v1.send("PATCH", `/v1/apps/${appId}/env`, { unset: [key] });
      load();
    } catch (e) {
      setError(message(e));
    } finally {
      setPending(false);
    }
  }

  return (
    <Card>
      <CardHeader><CardTitle>Environment variables</CardTitle></CardHeader>
      <CardContent className="space-y-4">
        {error && <p className="text-sm text-destructive">{error}</p>}
        {info && <p className="text-sm text-muted-foreground">{info}</p>}
        {!items.length && !rows.length && <p className="text-sm text-muted-foreground">No variables yet.</p>}
        {!!items.length && (
          <ul className="divide-y rounded-lg border">
            {items.map((row) => (
              <li key={row.key} className="flex flex-wrap items-center gap-2 px-3 py-2.5">
                <code className="min-w-32 flex-1 font-mono text-xs">{row.key}</code>
                <div className="flex min-w-40 flex-2 items-center gap-1">
                  <Input className="font-mono text-xs" type={row.revealed ? "text" : "password"} value={row.value ?? ""} onChange={(e) => setItems((cur) => cur.map((r) => r.key === row.key ? { ...r, value: e.target.value } : r))} />
                  <Button type="button" variant="ghost" size="icon" aria-label={row.revealed ? "Hide value" : "Show value"} onClick={() => setItems((cur) => cur.map((r) => r.key === row.key ? { ...r, revealed: !r.revealed } : r))}>
                    {row.revealed ? <EyeOff className="size-4" /> : <Eye className="size-4" />}
                  </Button>
                </div>
                <Button type="button" variant="ghost" size="icon" disabled={pending} onClick={() => remove(row.key)}><Trash2 className="size-4" /></Button>
              </li>
            ))}
          </ul>
        )}
        {!!rows.length && (
          <div className="space-y-2">
            <p className="text-xs font-medium text-muted-foreground">New variables</p>
            {rows.map((row) => (
              <div key={row.id} className="flex flex-wrap items-start gap-2">
                <Input className="min-w-40 flex-1 font-mono text-xs" placeholder="KEY" value={row.key} onChange={(e) => setRows((cur) => cur.map((r) => r.id === row.id ? { ...r, key: e.target.value } : r))} />
                <Input className="min-w-48 flex-2 font-mono text-xs" placeholder="value" value={row.value} onChange={(e) => setRows((cur) => cur.map((r) => r.id === row.id ? { ...r, value: e.target.value } : r))} />
                <Button type="button" variant="ghost" size="icon" onClick={() => setRows((cur) => cur.filter((r) => r.id !== row.id))}><Trash2 className="size-4" /></Button>
              </div>
            ))}
          </div>
        )}
        <div className="flex flex-wrap gap-2">
          <Button type="button" variant="outline" size="sm" disabled={pending} onClick={() => setRows((cur) => [...cur, { id: crypto.randomUUID(), key: "", value: "" }])}><Plus className="size-4" /> Add variable</Button>
          <Button type="button" size="sm" disabled={pending} onClick={save}>{pending && <Loader2 className="size-4 animate-spin" />} Save</Button>
        </div>
      </CardContent>
    </Card>
  );
}

export function Domains() {
  const { appId = "" } = useParams();
  const [target, setTarget] = useState("");
  const [items, setItems] = useState<{ id: string; hostname: string; status?: string; last_error?: string | null; dns_records?: { purpose: string; record_type: string; name: string; host?: string; zone?: string; value: string }[] }[]>([]);
  const [hostname, setHostname] = useState("");
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);
  const [copied, setCopied] = useState("");
  const [checking, setChecking] = useState("");

  async function check(host: string) {
    setChecking(host);
    setError("");
    try {
      await v1.send("POST", `/v1/apps/${appId}/domains/${encodeURIComponent(host)}/verify`);
    } catch (e) {
      // A failed check is saved on the domain and shown under it.
      if (!/dns_not_ready|does not point|lookup failed/i.test(message(e))) setError(message(e));
    } finally {
      setChecking("");
      load();
    }
  }

  function load() {
    v1.get<{ items: typeof items; target?: string }>(`/v1/apps/${appId}/domains`).then((r) => { setItems(r.items); setTarget(r.target || ""); }).catch((e) => setError(message(e)));
  }
  useEffect(load, [appId]);

  async function copy(text: string, id: string) {
    await navigator.clipboard.writeText(text);
    setCopied(id);
    setTimeout(() => setCopied((c) => (c === id ? "" : c)), 1500);
  }

  async function add(e: FormEvent) {
    e.preventDefault();
    setPending(true);
    setError("");
    try {
      await v1.send("POST", `/v1/apps/${appId}/domains`, { hostname });
      setHostname("");
      load();
    } catch (err) {
      setError(message(err));
    } finally {
      setPending(false);
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle className="flex items-center gap-2"><Globe className="size-4" /> Domains</CardTitle>
        <CardDescription className="space-y-2">
          <p className="flex flex-wrap items-center gap-2">
            <span>Point DNS at</span>
            <code className="rounded bg-muted px-1 py-0.5 font-mono text-xs text-foreground">{target || "—"}</code>
            {target && <Button type="button" size="sm" variant="outline" onClick={() => copy(target, "target")}>{copied === "target" ? <Check className="size-3.5" /> : <Copy className="size-3.5" />} {copied === "target" ? "Copied" : "Copy"}</Button>}
          </p>
          <p>After you add a domain, create the records shown under it at your DNS provider. Host is what goes in the provider&apos;s Host or Name field: <code className="font-mono">@</code> means the domain itself.</p>
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {error && <p className="text-sm text-destructive">{error}</p>}
        <form className="flex flex-col gap-2 sm:flex-row" onSubmit={add}>
          <Input className="font-mono text-sm" placeholder="www.example.com, example.com, or *.shop.example.com" value={hostname} onChange={(e) => setHostname(e.target.value)} />
          <Button type="submit" disabled={pending || !hostname.trim()}>{pending && <Loader2 className="size-4 animate-spin" />} Add domain</Button>
        </form>
        {!items.length && <p className="text-sm text-muted-foreground">No custom domains yet.</p>}
        {!!items.length && (
          <ul className="divide-y rounded-lg border">
            {items.map((d) => (
              <li key={d.id} className="space-y-2 px-3 py-2.5 text-sm">
                <div className="flex items-start justify-between gap-2">
                  <p className="break-all font-mono text-xs">{d.hostname}</p>
                  <span className={`rounded-md px-2 py-0.5 text-xs ${d.status === "active" ? "bg-emerald-500/15 text-emerald-700 dark:text-emerald-400" : "bg-muted"}`}>{d.status === "active" ? "Active" : "Waiting for DNS"}</span>
                </div>
                {d.status === "failed" && d.last_error && <p className="text-xs text-muted-foreground">Last check: {d.last_error}</p>}
                {(d.dns_records || []).map((rec, i) => (
                  <div key={i} className="space-y-1.5 rounded-md bg-muted/40 p-2 text-xs">
                    <p className="text-muted-foreground">{rec.purpose === "acme" ? "Certificate record" : "Record"}{rec.zone ? <> in <span className="font-mono">{rec.zone}</span></> : null}</p>
                    <div className="grid grid-cols-[4.5rem_minmax(0,1fr)_auto] items-center gap-x-2 gap-y-1">
                      <span className="text-muted-foreground">Type</span>
                      <span className="font-mono">{rec.record_type}{rec.record_type === "ALIAS" && <span className="font-sans text-muted-foreground"> (or ANAME / CNAME flattening)</span>}</span>
                      <span />
                      <span className="text-muted-foreground">Host</span>
                      <span className="break-all font-mono">{rec.host ?? rec.name}</span>
                      <Button type="button" size="sm" variant="ghost" className="h-6 px-2" onClick={() => copy(rec.host ?? rec.name, `${d.id}-${i}-h`)}>{copied === `${d.id}-${i}-h` ? <Check className="size-3.5" /> : <Copy className="size-3.5" />}</Button>
                      <span className="text-muted-foreground">Value</span>
                      <span className="break-all font-mono">{rec.value}</span>
                      <Button type="button" size="sm" variant="ghost" className="h-6 px-2" onClick={() => copy(rec.value, `${d.id}-${i}-v`)}>{copied === `${d.id}-${i}-v` ? <Check className="size-3.5" /> : <Copy className="size-3.5" />}</Button>
                    </div>
                  </div>
                ))}
                <div className="flex gap-2">
                  <Button type="button" size="sm" variant="outline" disabled={!!checking} onClick={() => check(d.hostname)}>{checking === d.hostname ? <><Loader2 className="size-3.5 animate-spin" /> Checking…</> : "Check DNS"}</Button>
                  <Button type="button" size="sm" variant="ghost" onClick={() => v1.send("DELETE", `/v1/apps/${appId}/domains/${encodeURIComponent(d.hostname)}`).then(load).catch((e) => setError(message(e)))}><Trash2 className="size-3.5" /> Remove</Button>
                </div>
              </li>
            ))}
          </ul>
        )}
      </CardContent>
    </Card>
  );
}

type MemoryPart = { kind: string; memory_bytes: number };
type AppUsage = { memory_bytes: number; running: boolean; memory_parts: MemoryPart[] };

function partLabel(kind: string) {
  return kind === "app" ? "App" : catalogLabel(kind);
}

function useAppUsage(appId: string) {
  const [usage, setUsage] = useState<AppUsage | null>(null);
  useEffect(() => {
    let stop = false;
    v1.get<AppUsage>(`/v1/apps/${appId}/usage`)
      .then((u) => { if (!stop) setUsage({ memory_bytes: u.memory_bytes ?? 0, running: !!u.running, memory_parts: u.memory_parts ?? [] }); })
      .catch(() => { if (!stop) setUsage(null); });
    return () => { stop = true; };
  }, [appId]);
  return usage;
}

type AddonView = { name: "list" } | { name: "add-pick" } | { name: "add-confirm"; entry: CatalogEntry } | { name: "detail"; kind: AddonKind };

export function Addons() {
  const { appId = "" } = useParams();
  const { app, reload } = useOutletContext<AppCtx>();
  const [view, setView] = useState<AddonView>({ name: "list" });
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);
  const [detachOpen, setDetachOpen] = useState(false);
  const [detachConfirm, setDetachConfirm] = useState("");
  const usage = useAppUsage(appId);
  const attached = new Set((app?.addons ?? []).map((a) => a.kind));

  async function attach(kind: string) {
    setPending(true);
    setError("");
    try {
      await v1.send("POST", `/v1/apps/${appId}/addons`, { kind });
      await reload();
      setView({ name: "list" });
    } catch (e) {
      setError(message(e));
    } finally {
      setPending(false);
    }
  }

  async function detach(kind: string) {
    setPending(true);
    setError("");
    try {
      await v1.send("DELETE", `/v1/apps/${appId}/addons/${kind}`);
      await reload();
      setDetachOpen(false);
      setDetachConfirm("");
      setView({ name: "list" });
    } catch (e) {
      setError(message(e));
    } finally {
      setPending(false);
    }
  }

  if (view.name === "add-pick") {
    return (
      <Card>
        <CardHeader className="space-y-1.5">
          <Button type="button" variant="ghost" size="sm" className="-ml-2 w-fit" onClick={() => setView({ name: "list" })}><ArrowLeft className="size-4" /> Back</Button>
          <CardTitle>Add addon</CardTitle>
          <CardDescription>Choose a service to attach. You will review the impact before anything is created.</CardDescription>
        </CardHeader>
        <CardContent className="space-y-2">
          {ADDON_CATALOG.map((entry) => {
            const open = entry.available && !attached.has(entry.kind);
            return (
              <button key={entry.kind} type="button" disabled={!open} onClick={() => open && setView({ name: "add-confirm", entry })} className={`flex w-full items-center gap-3 rounded-lg border px-3 py-3 text-left ${open ? "hover:border-primary/40 hover:bg-muted/40" : "cursor-not-allowed opacity-55"}`}>
                {entry.logo ? <img src={entry.logo} alt="" className="h-8 w-8 object-contain" /> : <span className="flex h-8 w-8 items-center justify-center rounded-md bg-muted text-[10px] font-semibold uppercase">{entry.name.slice(0, 2)}</span>}
                <span className="min-w-0 flex-1">
                  <span className="text-sm font-medium">{entry.name}</span>
                  <span className="block text-xs text-muted-foreground">{entry.description}</span>
                </span>
                {open && <ChevronRight className="size-4 text-muted-foreground" />}
              </button>
            );
          })}
        </CardContent>
      </Card>
    );
  }

  if (view.name === "add-confirm") {
    return (
      <Card>
        <CardHeader className="space-y-1.5">
          <Button type="button" variant="ghost" size="sm" className="-ml-2 w-fit" onClick={() => setView({ name: "add-pick" })}><ArrowLeft className="size-4" /> Back</Button>
          <CardTitle>Attach {view.entry.name}?</CardTitle>
          <CardDescription>Confirm before this addon is created for <code className="font-mono text-foreground">{appId}</code>.</CardDescription>
        </CardHeader>
        <CardContent className="space-y-4">
          <div className="rounded-lg border px-3 py-3 text-sm text-muted-foreground">{view.entry.attachWarning}</div>
          {error && <p className="text-sm text-destructive">{error}</p>}
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" onClick={() => setView({ name: "list" })}>Cancel</Button>
            <Button type="button" disabled={pending} onClick={() => attach(view.entry.kind)}>{pending && <Loader2 className="size-4 animate-spin" />} Attach {view.entry.name}</Button>
          </div>
        </CardContent>
      </Card>
    );
  }

  if (view.name === "detail") {
    const entry = catalogEntry(view.kind);
    const can = detachConfirm.trim() === view.kind;
    const part = usage?.memory_parts.find((p) => p.kind === view.kind);
    return (
      <Card>
        <CardHeader className="space-y-1.5">
          <Button type="button" variant="ghost" size="sm" className="-ml-2 w-fit" onClick={() => setView({ name: "list" })}><ArrowLeft className="size-4" /> Back</Button>
          <CardTitle>{catalogLabel(view.kind)}</CardTitle>
          <CardDescription>Attached to <code className="font-mono text-foreground">{appId}</code></CardDescription>
        </CardHeader>
        <CardContent className="space-y-6">
          <p className="text-sm text-muted-foreground">{entry?.description}</p>
          <div className="grid gap-4 text-sm sm:grid-cols-2">
            <div>
              <p className="text-muted-foreground">Isolate</p>
              <p className="mt-1">{usage == null ? "—" : usage.running ? "Running" : "Sleeping"}</p>
            </div>
            <div>
              <p className="text-muted-foreground">Memory</p>
              <p className="mt-1 font-mono text-xs">{usage == null ? "—" : bytes(part?.memory_bytes ?? 0)}</p>
              <p className="mt-1 text-xs text-muted-foreground">This addon’s share. The overview total adds the app and every addon.</p>
            </div>
          </div>
          {view.kind === "valkey" ? (
            <p className="text-xs text-muted-foreground">At deploy and at runtime, Lacho sets <code className="font-mono">REDIS_URL</code> unless you already set that key yourself.</p>
          ) : (
            <p className="text-xs text-muted-foreground">At deploy, Lacho injects <code className="font-mono">DATABASE_URL</code>. In the running app the addon is on loopback. There is no public database URL.</p>
          )}
          <div className="space-y-2">
            <p className="text-sm font-medium">Backups</p>
            <Backups appId={appId} addon={view.kind} />
          </div>
          <div className="space-y-3 rounded-lg border border-destructive/40 p-4">
            <p className="text-sm font-medium text-destructive">Remove addon</p>
            <p className="text-xs text-muted-foreground">{entry?.detachWarning}</p>
            <Button type="button" size="sm" variant="destructive" onClick={() => setDetachOpen(true)}>Remove {catalogLabel(view.kind)}…</Button>
          </div>
          <AlertDialog open={detachOpen} onOpenChange={setDetachOpen}>
            <AlertDialogContent>
              <AlertDialogHeader>
                <AlertDialogTitle>Remove {catalogLabel(view.kind)}?</AlertDialogTitle>
                <AlertDialogDescription>
                  {entry?.detachWarning} Type <code className="rounded bg-muted px-1 py-0.5 font-mono text-xs text-foreground">{view.kind}</code> to confirm.
                </AlertDialogDescription>
              </AlertDialogHeader>
              <div className="space-y-2">
                <Label htmlFor="detach-confirm">Addon kind</Label>
                <Input id="detach-confirm" value={detachConfirm} placeholder={view.kind} onChange={(e) => setDetachConfirm(e.target.value)} />
              </div>
              {error && <p className="text-sm text-destructive">{error}</p>}
              <AlertDialogFooter>
                <AlertDialogCancel>Cancel</AlertDialogCancel>
                <Button variant="destructive" disabled={!can || pending} onClick={() => detach(view.kind)}>{pending && <Loader2 className="size-4 animate-spin" />} Remove permanently</Button>
              </AlertDialogFooter>
            </AlertDialogContent>
          </AlertDialog>
        </CardContent>
      </Card>
    );
  }

  return (
    <Card>
      <CardHeader className="flex flex-row items-start justify-between gap-4 space-y-0">
        <div className="space-y-1.5">
          <CardTitle>Addons</CardTitle>
          <CardDescription>
            Durable host-managed services for this app (databases, stores). Attaching or removing changes persistence — review before you confirm. When a SQL addon is attached, Lacho sets <code className="font-mono text-foreground">DATABASE_URL</code>. Valkey sets <code className="font-mono text-foreground">REDIS_URL</code>.
          </CardDescription>
        </div>
        <Button type="button" size="sm" disabled={pending || ADDON_CATALOG.every((c) => attached.has(c.kind))} onClick={() => setView({ name: "add-pick" })}>
          <Plus className="size-4" /> Add addon
        </Button>
      </CardHeader>
      <CardContent>
        {error && <p className="mb-3 text-sm text-destructive">{error}</p>}
        {!app?.addons?.length && <p className="text-sm text-muted-foreground">No addons attached.</p>}
        {!!app?.addons?.length && (
          <ul className="divide-y rounded-lg border">
            {app.addons.map((addon) => (
              <li key={addon.kind}>
                <button type="button" className="flex w-full items-center gap-3 px-3 py-3 text-left hover:bg-muted/40" onClick={() => setView({ name: "detail", kind: addon.kind as AddonKind })}>
                  {catalogEntry(addon.kind)?.logo && <img src={catalogEntry(addon.kind)!.logo} alt="" className="h-8 w-8 object-contain" />}
                  <span className="min-w-0 flex-1">
                    <span className="block text-sm font-medium">{catalogLabel(addon.kind)}</span>
                    <span className="block text-xs text-muted-foreground">{catalogEntry(addon.kind)?.description}</span>
                  </span>
                  <ChevronRight className="size-4 text-muted-foreground" />
                </button>
              </li>
            ))}
          </ul>
        )}
      </CardContent>
    </Card>
  );
}

const SCOPES = ["*", "org:read", "org:admin", "org:owner", "apps:read", "apps:write", "deploy", "env:read", "env:write", "run", "data", "logs:read"];

export function Keys() {
  const { orgId } = useOutletContext<AppCtx>();
  const { appId = "" } = useParams();
  const [items, setItems] = useState<{ id: string; name: string; prefix?: string; scopes?: string[] }[]>([]);
  const [open, setOpen] = useState(false);
  const [name, setName] = useState("");
  const [scopes, setScopes] = useState<string[]>(["apps:read", "deploy", "logs:read"]);
  const [token, setToken] = useState("");
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);

  function load() {
    v1.get<{ items: typeof items }>(`/v1/orgs/${orgId}/keys?app=${appId}`).then((r) => setItems(r.items)).catch((e) => setError(message(e)));
  }
  useEffect(load, [orgId, appId]);

  async function create(e: FormEvent) {
    e.preventDefault();
    setPending(true);
    setError("");
    try {
      const created = await v1.send<{ token?: string }>("POST", `/v1/orgs/${orgId}/keys`, { name, app: appId, scopes });
      setToken(created.token ?? "");
      setOpen(false);
      setName("");
      load();
    } catch (err) {
      setError(message(err));
    } finally {
      setPending(false);
    }
  }

  return (
    <Card>
      <CardHeader className="flex flex-row items-start justify-between gap-3 space-y-0">
        <div>
          <CardTitle>API keys</CardTitle>
          <CardDescription>Keys for this app. The token is shown once.</CardDescription>
        </div>
        {!open && <Button size="sm" onClick={() => setOpen(true)}><Plus className="size-4" /> New key</Button>}
      </CardHeader>
      <CardContent className="space-y-4">
        {token && <p className="break-all rounded-md border bg-muted p-3 font-mono text-xs">Copy this token now. It is shown once.<br />{token}</p>}
        {open && (
          <form className="space-y-3" onSubmit={create}>
            <div className="space-y-2">
              <Label htmlFor="key-name">Name</Label>
              <Input id="key-name" value={name} onChange={(e) => setName(e.target.value)} required />
            </div>
            <div className="flex flex-wrap gap-1.5">
              {SCOPES.map((scope) => (
                <button key={scope} type="button" className={cn("rounded-full border px-2.5 py-1 font-mono text-xs", scopes.includes(scope) ? "border-primary bg-primary text-primary-foreground" : "text-muted-foreground hover:bg-muted")} onClick={() => setScopes((cur) => cur.includes(scope) ? cur.filter((s) => s !== scope) : [...cur, scope])}>
                  {scope}
                </button>
              ))}
            </div>
            <div className="flex gap-2">
              <Button type="submit" size="sm" disabled={pending || !name.trim() || !scopes.length}>{pending && <Loader2 className="size-4 animate-spin" />} Create key</Button>
              <Button type="button" size="sm" variant="ghost" onClick={() => setOpen(false)}>Cancel</Button>
            </div>
          </form>
        )}
        {error && <p className="text-sm text-destructive">{error}</p>}
        {!items.length && <p className="text-sm text-muted-foreground">No keys yet.</p>}
        {!!items.length && (
          <ul className="divide-y rounded-lg border">
            {items.map((k) => (
              <li key={k.id} className="flex flex-wrap items-center gap-2 px-3 py-2.5">
                <div className="min-w-0 flex-1">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="text-sm font-medium">{k.name}</span>
                    {(k.scopes || []).map((scope) => <span key={scope} className="rounded-full bg-muted px-2 py-0.5 font-mono text-[11px] text-muted-foreground">{scope}</span>)}
                  </div>
                  {k.prefix && <p className="mt-0.5 font-mono text-xs text-muted-foreground">{k.prefix}…</p>}
                </div>
                <Button type="button" size="sm" variant="ghost" className="text-destructive" onClick={() => v1.send("DELETE", `/v1/keys/${k.id}`).then(load).catch((e) => setError(message(e)))}>
                  <Trash2 className="size-3.5" /> Revoke
                </Button>
              </li>
            ))}
          </ul>
        )}
      </CardContent>
    </Card>
  );
}

export function Settings() {
  const { appId = "" } = useParams();
  const { app, reload, orgId, githubOn: githubConfigured } = useOutletContext<AppCtx>();
  const navigate = useNavigate();
  const [open, setOpen] = useState(false);
  const [confirm, setConfirm] = useState("");
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const [saved, setSaved] = useState("");
  const [mode, setMode] = useState<"github" | "folder">("folder");
  const [repo, setRepo] = useState("");
  const [branch, setBranch] = useState("main");
  const [root, setRoot] = useState("");
  const [autodeploy, setAutodeploy] = useState(true);
  const [serverDir, setServerDir] = useState("");
  const [uiDir, setUiDir] = useState("");
  const [repos, setRepos] = useState<string[]>([]);
  const loaded = useRef("");
  const sourceMode = githubConfigured ? mode : "folder";

  useEffect(() => {
    if (!app) return;
    const signature = [
      app.id,
      app.git?.repo ?? "",
      app.git?.branch ?? "",
      app.git?.root ?? "",
      String(app.git?.autodeploy ?? true),
      app.server ?? "",
      app.ui ?? "",
    ].join("|");
    if (loaded.current === signature) return;
    loaded.current = signature;
    setMode(app.git?.repo ? "github" : "folder");
    setRepo(app.git?.repo ?? "");
    setBranch(app.git?.branch || "main");
    setRoot(app.git?.root || "");
    setAutodeploy(app.git?.autodeploy !== false);
    setServerDir(app.server ?? "");
    setUiDir(app.ui ?? "");
  }, [app]);

  useEffect(() => {
    if (!orgId || !githubConfigured || mode !== "github") return;
    v1.get<{ items: { full_name: string }[] }>(`/v1/orgs/${orgId}/github/repos`)
      .then((res) => setRepos(res.items.map((item) => item.full_name)))
      .catch(() => setRepos([]));
  }, [orgId, githubConfigured, mode]);

  async function remove() {
    setPending(true);
    setError("");
    try {
      await v1.send("DELETE", `/v1/apps/${appId}`);
      navigate("/apps");
    } catch (e) {
      setError(message(e));
    } finally {
      setPending(false);
    }
  }

  async function save(e: FormEvent) {
    e.preventDefault();
    setError("");
    setSaved("");
    if (sourceMode === "github" && !repo.trim()) {
      setError("Set the repository");
      return;
    }
    setPending(true);
    try {
      await v1.send("PATCH", `/v1/apps/${appId}`, {
        server: serverDir.trim(),
        ui: uiDir.trim(),
      });
      if (sourceMode === "github") {
        await v1.send("PUT", `/v1/apps/${appId}/git`, {
          repo: repo.trim(),
          branch: branch.trim() || "main",
          root: root.trim() || null,
          autodeploy,
        });
      } else if (githubConfigured && app?.git?.repo) {
        await v1.send("DELETE", `/v1/apps/${appId}/git`);
      }
      await reload();
      setSaved("Saved. Deployments uses this on the next build.");
    } catch (err) {
      setError(message(err));
    } finally {
      setPending(false);
    }
  }

  return (
    <div className="space-y-4">
      <form className="space-y-4" onSubmit={save}>
        <Card>
          <CardHeader>
            <CardTitle className="flex items-center gap-2">{githubConfigured ? <Github className="size-4" /> : <FolderUp className="size-4" />} Source</CardTitle>
            <CardDescription>{githubConfigured ? "Saving changes what the next build uses. Upload and build happen on Deployments." : "A folder deploys once from this computer. Upload and build happen on Deployments."}</CardDescription>
          </CardHeader>
          <CardContent className="space-y-4">
            {githubConfigured && (
              <div className="flex gap-2">
                <Button type="button" size="sm" variant={sourceMode === "github" ? "default" : "outline"} onClick={() => setMode("github")}><Github className="size-4" /> GitHub</Button>
                <Button type="button" size="sm" variant={sourceMode === "folder" ? "default" : "outline"} onClick={() => setMode("folder")}><FolderUp className="size-4" /> Folder</Button>
              </div>
            )}
            {sourceMode === "github" && (
              <>
                <div className="space-y-2">
                  <Label htmlFor="repo">Repository</Label>
                  <Input id="repo" className="font-mono text-xs" list="repo-choices" placeholder="owner/name or https://github.com/owner/name" value={repo} onChange={(e) => setRepo(e.target.value)} />
                  <datalist id="repo-choices">
                    {repos.map((name) => <option key={name} value={name} />)}
                  </datalist>
                </div>
                <div className="grid gap-4 sm:grid-cols-2">
                  <div className="space-y-2">
                    <Label htmlFor="branch">Branch</Label>
                    <Input id="branch" className="font-mono text-xs" value={branch} onChange={(e) => setBranch(e.target.value)} />
                  </div>
                  <div className="space-y-2">
                    <Label htmlFor="root">Directory in the repo <span className="font-normal text-muted-foreground">(optional)</span></Label>
                    <Input id="root" className="font-mono text-xs" placeholder="apps/docs" value={root} onChange={(e) => setRoot(e.target.value)} />
                  </div>
                </div>
                <label className="flex items-start gap-2 text-sm">
                  <input type="checkbox" className="mt-0.5 size-4 rounded border" checked={autodeploy} onChange={(e) => setAutodeploy(e.target.checked)} />
                  <span>Autodeploy on push</span>
                </label>
              </>
            )}
            {sourceMode === "folder" && (
              <p className="text-sm text-muted-foreground">{app?.snapshot ? "A folder snapshot is stored. Upload on Deployments replaces it. Build again there builds this one." : "No snapshot stored yet. Upload a folder on Deployments."}</p>
            )}
          </CardContent>
        </Card>
        <Card>
          <CardHeader>
            <CardTitle>Code</CardTitle>
            <CardDescription>Paths are directories inside the project. Leave web empty when index.html is at the project root. The next deploy uses them.</CardDescription>
          </CardHeader>
          <CardContent className="grid gap-4 sm:grid-cols-2">
            <div className="space-y-2">
              <Label htmlFor="server-dir">Server</Label>
              <Input id="server-dir" className="font-mono text-xs" placeholder="server" value={serverDir} onChange={(e) => setServerDir(e.target.value)} />
              <p className="text-xs text-muted-foreground">The guest program (Rust or Go). Empty when the app is only pages.</p>
            </div>
            <div className="space-y-2">
              <Label htmlFor="ui-dir">Web</Label>
              <Input id="ui-dir" className="font-mono text-xs" placeholder="client" value={uiDir} onChange={(e) => setUiDir(e.target.value)} />
              <p className="text-xs text-muted-foreground">The web project. Empty when index.html is at the project root, or when the app is only the server.</p>
            </div>
          </CardContent>
        </Card>
        {error && <p className="text-sm text-destructive">{error}</p>}
        {saved && <p className="text-sm text-muted-foreground">{saved}</p>}
        <Button type="submit" disabled={pending}>{pending && <Loader2 className="size-4 animate-spin" />} Save</Button>
      </form>
      <Card className="border-destructive/40">
        <CardHeader>
          <CardTitle>Danger zone</CardTitle>
          <CardDescription>Permanently delete this app and its deploys.</CardDescription>
        </CardHeader>
        <CardContent>
          <Button variant="destructive" onClick={() => setOpen(true)}><Trash2 className="size-4" /> Delete app</Button>
          <AlertDialog open={open} onOpenChange={setOpen}>
            <AlertDialogContent>
              <AlertDialogHeader>
                <AlertDialogTitle>Delete app</AlertDialogTitle>
                <AlertDialogDescription>
                  This permanently deletes <span className="font-medium text-foreground">{app?.name || appId}</span> and its deploys. This cannot be undone. Type <code className="rounded bg-muted px-1 py-0.5 font-mono text-xs text-foreground">{appId}</code> to confirm.
                </AlertDialogDescription>
              </AlertDialogHeader>
              <div className="space-y-2">
                <Label htmlFor="delete-confirm">App ID</Label>
                <Input id="delete-confirm" className="font-mono text-sm" placeholder={appId} value={confirm} onChange={(e) => setConfirm(e.target.value)} />
              </div>
              {error && <p className="text-sm text-destructive">{error}</p>}
              <AlertDialogFooter>
                <AlertDialogCancel>Cancel</AlertDialogCancel>
                <Button variant="destructive" disabled={confirm !== appId || pending} onClick={remove}>{pending && <Loader2 className="size-4 animate-spin" />} Delete app</Button>
              </AlertDialogFooter>
            </AlertDialogContent>
          </AlertDialog>
        </CardContent>
      </Card>
    </div>
  );
}
