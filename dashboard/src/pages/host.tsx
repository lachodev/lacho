import { useEffect, useState } from "react";
import { NavLink, Outlet, useOutletContext } from "react-router-dom";
import { Backups } from "@/components/backups";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { v1 } from "@/lib/api";
import { bytes, cn } from "@/lib/utils";

type HostStatus = {
  version?: string;
  profile?: string;
  process?: { memory_bytes?: number; resident_bytes?: number };
  guests?: { memory_bytes?: number; warm?: number };
  public_base?: string;
  public_url_scheme?: string;
  public_port?: number | null;
  dashboard_url?: string | null;
  data_dir?: string;
  org_creation?: string;
  tls?: string;
  listen?: { api?: string | null; http?: string | null; https?: string | null; redirect_https?: boolean };
  builder?: { runtimes?: { id?: string; enabled?: boolean }[] };
  github_app?: { configured?: boolean; slug?: string | null };
  plugins?: string[];
  ui?: { slot?: string; source?: string }[];
  addons?: string[];
  upload_max_bytes?: number;
  sign_in?: string;
  backup?: string | null;
};

type HostCtx = { status: HostStatus | null; error: string };

const GROUPS = [
  ["Host", [["", "Overview"], ["runtimes", "Runtimes"], ["plugins", "Plugins"]]],
  ["Server", [["config", "Config"], ["backups", "Backups"]]],
] as const;

function Row({ label, value }: { label: string; value: string }) {
  return (
    <div>
      <p className="text-muted-foreground">{label}</p>
      <p className="mt-1 break-all font-mono text-xs">{value || "—"}</p>
    </div>
  );
}

export function Host() {
  const [status, setStatus] = useState<HostStatus | null>(null);
  const [error, setError] = useState("");

  useEffect(() => {
    let stop = false;
    function load() {
      v1.get<HostStatus>("/v1/status")
        .then((s) => { if (!stop) { setStatus(s); setError(""); } })
        .catch(() => { if (!stop) setError("The host status is unavailable."); });
    }
    load();
    const timer = setInterval(load, 2000);
    return () => { stop = true; clearInterval(timer); };
  }, []);

  const item = "flex w-full items-center rounded-md px-2 py-1.5 text-left text-sm";

  return (
    <div className="space-y-6">
      <div>
        <h1 className="text-2xl font-semibold tracking-tight">Host</h1>
        <p className="text-sm text-muted-foreground">This Lacho process. Keys and secrets stay off this page.</p>
      </div>
      <div className="md:grid md:grid-cols-[11rem_minmax(0,1fr)] md:items-start md:gap-6">
        <aside className="md:sticky md:top-0">
          <nav className="rounded-lg border bg-card p-2 shadow-sm">
            {GROUPS.map(([title, links], gi) => (
              <div key={title}>
                <div className={cn("px-2 pb-1.5 text-[11px] font-medium uppercase tracking-wider text-muted-foreground", gi === 0 ? "pt-1" : "mt-3")}>{title}</div>
                {links.map(([path, label]) => (
                  <NavLink key={path || "overview"} to={path ? `/settings/${path}` : "/settings"} end={path === ""} className={({ isActive }) => cn(item, isActive ? "bg-muted font-medium text-foreground" : "text-muted-foreground hover:bg-muted/60 hover:text-foreground")}>
                    {label}
                  </NavLink>
                ))}
              </div>
            ))}
          </nav>
        </aside>
        <div className="min-w-0">
          <Outlet context={{ status, error } satisfies HostCtx} />
        </div>
      </div>
    </div>
  );
}

export function HostOverview() {
  const { status, error } = useOutletContext<HostCtx>();
  return (
    <div className="space-y-4">
      {error && <p className="text-sm text-destructive">{error}</p>}
      <Card>
        <CardHeader>
          <CardTitle>Build</CardTitle>
          <CardDescription>The binary that is running.</CardDescription>
        </CardHeader>
        <CardContent className="grid gap-4 text-sm sm:grid-cols-2">
          <Row label="Version" value={status?.version ?? ""} />
          <Row label="Profile" value={status?.profile ?? ""} />
        </CardContent>
      </Card>
      <Card>
        <CardHeader>
          <CardTitle>Memory</CardTitle>
          <CardDescription>This process, separate from the memory of running apps.</CardDescription>
        </CardHeader>
        <CardContent className="grid gap-4 text-sm sm:grid-cols-3">
          <div>
            <p className="text-muted-foreground">Process</p>
            <p className="mt-1 font-mono text-xs">{status ? bytes(status.process?.memory_bytes ?? 0) : "—"}</p>
            <p className="mt-1 text-xs text-muted-foreground">Memory this process holds.</p>
          </div>
          <div>
            <p className="text-muted-foreground">Resident</p>
            <p className="mt-1 font-mono text-xs">{status ? bytes(status.process?.resident_bytes ?? 0) : "—"}</p>
            <p className="mt-1 text-xs text-muted-foreground">Includes the executable mapped into the process.</p>
          </div>
          <div>
            <p className="text-muted-foreground">Guests</p>
            <p className="mt-1 font-mono text-xs">{status ? bytes(status.guests?.memory_bytes ?? 0) : "—"}</p>
            <p className="mt-1 text-xs text-muted-foreground">{status ? `${status.guests?.warm ?? 0} warm` : "—"}</p>
          </div>
        </CardContent>
      </Card>
    </div>
  );
}

export function HostPlugins() {
  const { status, error } = useOutletContext<HostCtx>();
  return (
    <div className="space-y-4">
      {error && <p className="text-sm text-destructive">{error}</p>}
      <Card>
        <CardHeader>
          <CardTitle>Plugins</CardTitle>
          <CardDescription>Registered with this process.</CardDescription>
        </CardHeader>
        <CardContent className="space-y-4 text-sm">
          {status?.plugins?.length ? (
            <ul className="flex flex-wrap gap-2">
              {status.plugins.map((name) => (
                <li key={name} className="rounded-md border px-2 py-1 font-mono text-xs">{name}</li>
              ))}
            </ul>
          ) : (
            <p className="text-muted-foreground">{status ? "None registered." : "—"}</p>
          )}
          {!!status?.ui?.length && (
            <div className="space-y-2">
              {status.ui.map((item) => (
                <p key={`${item.slot}-${item.source}`} className="font-mono text-xs">{item.slot} · {item.source}</p>
              ))}
            </div>
          )}
        </CardContent>
      </Card>
    </div>
  );
}

function runtimeName(id?: string) {
  if (id === "rust") return "Rust";
  if (id === "go") return "Go";
  return id || "—";
}

export function HostRuntimes() {
  const { status, error } = useOutletContext<HostCtx>();
  const runtimes = status?.builder?.runtimes ?? [];
  return (
    <div className="space-y-4">
      {error && <p className="text-sm text-destructive">{error}</p>}
      <Card>
        <CardHeader>
          <CardTitle>Runtimes</CardTitle>
          <CardDescription>Compilers this process can run. `[builder]` in lacho.toml turns one on. A restart applies the file.</CardDescription>
        </CardHeader>
        <CardContent className="space-y-3 text-sm">
          {runtimes.length ? (
            runtimes.map((runtime) => (
              <div key={runtime.id} className="flex items-center justify-between rounded-md border px-3 py-2">
                <span className="text-sm">{runtimeName(runtime.id)}</span>
                <span className="text-xs text-muted-foreground">{runtime.enabled ? "On" : "Off"}</span>
              </div>
            ))
          ) : (
            <p className="text-muted-foreground">{status ? "None." : "—"}</p>
          )}
        </CardContent>
      </Card>
    </div>
  );
}

export function HostConfig() {
  const { status, error } = useOutletContext<HostCtx>();
  const listen = status?.listen;
  const github = status?.github_app?.configured
    ? status.github_app.slug || "Configured"
    : "Not configured";
  return (
    <div className="space-y-4">
      {error && <p className="text-sm text-destructive">{error}</p>}
      <Card>
        <CardHeader>
          <CardTitle>Config</CardTitle>
          <CardDescription>From lacho.toml. Changing the file needs a restart.</CardDescription>
        </CardHeader>
        <CardContent className="grid gap-4 text-sm sm:grid-cols-2">
          <Row label="Public base" value={status ? `${status.public_url_scheme ?? "http"}://${status.public_base ?? ""}${status.public_port ? `:${status.public_port}` : ""}` : ""} />
          <Row label="Dashboard" value={status?.dashboard_url ?? ""} />
          <Row label="API" value={listen?.api ?? ""} />
          <Row label="HTTP" value={listen?.http ?? ""} />
          <Row label="HTTPS" value={listen?.https ?? ""} />
          <Row label="Redirect to HTTPS" value={listen ? (listen.redirect_https ? "Yes" : "No") : ""} />
          <Row label="TLS" value={status?.tls ?? ""} />
          <Row
            label="Runtimes"
            value={
              status
                ? (status.builder?.runtimes ?? [])
                    .filter((runtime) => runtime.enabled)
                    .map((runtime) => runtimeName(runtime.id))
                    .join(", ")
                : ""
            }
          />
          <Row label="Addons" value={(status?.addons ?? []).join(", ")} />
          <Row label="Upload limit" value={status ? bytes(status.upload_max_bytes ?? 0) : ""} />
          <Row label="Sign in" value={status?.sign_in ?? ""} />
          <Row label="GitHub app" value={status ? github : ""} />
          <Row label="Data directory" value={status?.data_dir ?? ""} />
          <Row label="Backup" value={status?.backup ?? ""} />
        </CardContent>
      </Card>
    </div>
  );
}

export function HostBackups() {
  return (
    <Card>
      <CardHeader>
        <CardTitle>Backups</CardTitle>
        <CardDescription>This server: the database, TLS material, and platform key.</CardDescription>
      </CardHeader>
      <CardContent>
        <Backups />
      </CardContent>
    </Card>
  );
}
