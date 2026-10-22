import { Loader2, Plus, RefreshCw, Unplug } from "lucide-react";
import { useEffect, useState } from "react";
import { Link, useOutletContext } from "react-router-dom";
import { Button, buttonVariants } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import type { ShellContext } from "@/components/layout/shell";
import { v1 } from "@/lib/api";
import { cn, message } from "@/lib/utils";

type AppRow = {
  id: string;
  name: string;
  status: string;
  url?: string;
  git?: { repo?: string; branch?: string; root?: string | null } | null;
};

export function Apps() {
  const { orgId } = useOutletContext<ShellContext>();
  const [items, setItems] = useState<AppRow[] | null>(null);
  const [githubOn, setGithubOn] = useState(false);
  const [error, setError] = useState("");
  const [pending, setPending] = useState(false);

  function load() {
    if (!orgId) return;
    setPending(true);
    v1.get<{ items: AppRow[] }>(`/v1/orgs/${orgId}/apps`)
      .then((r) => {
        setItems(r.items);
        setError("");
      })
      .catch((e) => setError(message(e)))
      .finally(() => setPending(false));
  }

  useEffect(load, [orgId]);

  useEffect(() => {
    if (!orgId) return;
    v1.get<{ configured?: boolean }>(`/v1/orgs/${orgId}/github`)
      .then((status) => setGithubOn(status.configured === true))
      .catch(() => setGithubOn(false));
  }, [orgId]);

  return (
    <div className="space-y-8">
      <div className="flex flex-wrap items-end justify-between gap-4">
        <div>
          <h1 className="text-2xl font-semibold tracking-tight">Apps</h1>
          <p className="mt-1 text-sm text-muted-foreground">{githubOn ? "Deploy from GitHub or a folder." : "Deploy from a folder on this computer."}</p>
        </div>
        <div className="flex gap-2">
          <Button variant="outline" size="sm" disabled={pending} onClick={load}>
            <RefreshCw className={cn("size-4", pending && "animate-spin")} />
            Refresh
          </Button>
          <Link to="/apps/new" className={cn(buttonVariants())}>
            <Plus className="size-4" />
            New app
          </Link>
        </div>
      </div>

      {error && (
        <Card className="border-dashed">
          <CardHeader>
            <div className="flex size-10 items-center justify-center rounded-lg bg-muted">
              <Unplug className="size-5 text-muted-foreground" />
            </div>
            <CardTitle className="mt-2">Can’t load apps</CardTitle>
            <CardDescription>{error}</CardDescription>
          </CardHeader>
          <CardContent>
            <Button variant="outline" disabled={pending} onClick={load}>
              <RefreshCw className="size-4" />
              Retry
            </Button>
          </CardContent>
        </Card>
      )}

      {!error && items === null && (
        <div className="flex items-center gap-2 text-sm text-muted-foreground">
          <Loader2 className="size-4 animate-spin" />
          Loading apps…
        </div>
      )}

      {!error && items?.length === 0 && (
        <Card className="border-dashed">
          <CardHeader>
            <CardTitle>No apps yet</CardTitle>
            <CardDescription>{githubOn ? "Connect a GitHub repository or upload a folder to create your first app." : "Upload a folder to create your first app."}</CardDescription>
          </CardHeader>
          <CardContent>
            <Link to="/apps/new" className={cn(buttonVariants())}>
              <Plus className="size-4" />
              New app
            </Link>
          </CardContent>
        </Card>
      )}

      {!error && !!items?.length && (
        <div className="overflow-hidden rounded-xl border">
          <table className="w-full text-sm">
            <thead className="border-b bg-muted/40 text-left text-muted-foreground">
              <tr>
                <th className="px-4 py-3 font-medium">App</th>
                {githubOn && <th className="px-4 py-3 font-medium">Repository</th>}
                <th className="px-4 py-3 font-medium">Status</th>
                <th className="px-4 py-3 font-medium">URL</th>
              </tr>
            </thead>
            <tbody>
              {items.map((app) => (
                <tr key={app.id} className="border-b last:border-0 hover:bg-muted/30">
                  <td className="px-4 py-3">
                    <Link to={`/apps/${app.id}`} className="font-medium text-primary hover:underline">{app.name}</Link>
                    <p className="font-mono text-xs text-muted-foreground">{app.id}</p>
                  </td>
                  {githubOn && (
                    <td className="px-4 py-3 font-mono text-xs text-muted-foreground">
                      {app.git?.repo ? (
                        <>
                          {app.git.repo}
                          <span className="text-foreground/70">@{app.git.branch}</span>
                          {app.git.root && <span className="block">{app.git.root}</span>}
                        </>
                      ) : "—"}
                    </td>
                  )}
                  <td className="px-4 py-3">
                    <span className="rounded-md bg-muted px-2 py-0.5 text-xs capitalize">{app.status}</span>
                  </td>
                  <td className="px-4 py-3">
                    {app.url ? (
                      <a href={app.url} target="_blank" rel="noreferrer" className="font-mono text-xs text-primary hover:underline">{app.url}</a>
                    ) : <span className="text-muted-foreground">—</span>}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}
